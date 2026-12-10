//! A plugin run in the chat, off the UI thread (`docs/decision-engine.md`,
//! slice E4): the engine's host loop (`engine::run_plugin`) on the run's
//! thread, its calls and session work sent to the window like a steps
//! run's ([`super::worker::WindowDesk`]), and the chat as its
//! [`Person`]. The window learns a run from the record's rows alone
//! ([`FromPlugin::Rows`]): the items, their answers, every model request
//! and call. So a run that is going on and a run read back from its folder
//! draw from the same rows (`crate::run_blocks`).
//!
//! The run is kept in its folder after every step (`run.json`,
//! `record.jsonl`), and the bundle's item layouts beside them
//! (`crate::run_blocks::ITEMS_FILE`), so its items draw again after the plugin changed or
//! was removed.
use super::worker::{Connect, FromRun, RunJob, WindowDesk};
use serde_json::{Map, Value};
use sparksmith_assist::RunConfig;
use sparksmith_assist::engine::{
    Bundle, Open, Person, PluginOutcome, PluginRun, Run, Shown, StepRow, Waited, run_plugin,
};
use sparksmith_assist::workflow::Loaded;
use sparksmith_automation::Grant;
use sparksmith_automation::cancel::Cancel;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

/// How long a run waiting for the person sleeps between looks at Stop.
const POLL: Duration = Duration::from_millis(50);
/// How long a call that waits for the window waits before it is tried
/// again.
const WINDOW_RETRY: Duration = Duration::from_millis(500);
/// Where a bundle keeps its item layouts.
const ITEMS: &str = "data/items/";

/// What a plugin run's thread tells the window.
pub enum FromPlugin {
    /// The run is about to start: its plugin's title, its item layouts by
    /// name (the text of each `data/items/<name>.json`) and its folder.
    Started {
        title: String,
        layouts: BTreeMap<String, String>,
        /// The documents the run was given, by title, for the pages its
        /// excerpts cite.
        documents: BTreeMap<String, PathBuf>,
        /// "Not tuned for your model; …" when the plugin has no harness for
        /// the run's model and it runs on its fallback.
        warning: Option<String>,
        folder: Option<PathBuf>,
    },
    /// The record's rows since the last.
    Rows(Vec<StepRow>),
    /// The items and decisions the run waits on now.
    Waiting(Vec<u32>),
    /// A call of the run waits for the window, which is busy with this (in
    /// its words); `None`: the window is free and the run goes on.
    Window(Option<String>),
    /// Something the person should know about the run (a warning).
    Note(String),
    /// An item's data as shown, with what the run holds by handle put in
    /// (the record keeps the data as the plugin wrote it).
    ItemData { id: u32, data: serde_json::Value },
    /// Child run `n` (from 1) started: its item layouts by name.
    ChildStarted {
        n: u32,
        layouts: BTreeMap<String, String>,
    },
    /// Child run `n`'s record rows since the last, its ids its own.
    ChildRows { n: u32, rows: Vec<StepRow> },
    /// The run ended, or was refused before anything ran.
    Done(Box<Result<PluginOutcome, String>>),
}

/// What the run block and the chat say when `bundle` has no harness made
/// for `model` and runs on its fallback (or the generic one); `None` when
/// a harness lists the model or the person named one.
/// What the run says of where its plugin comes from: a person's copy is
/// named with its version and folder, and the shipped version it runs in
/// place of. `None` for the shipped one.
pub fn own_copy(loaded: &Loaded) -> Option<String> {
    (loaded.source == sparksmith_assist::workflow::load::Source::User).then(|| {
        let instead = loaded
            .replaces
            .as_ref()
            .map(|v| format!(" in place of the shipped {v}"))
            .unwrap_or_default();
        format!(
            "Your copy, version {}{instead}, from {}",
            loaded.workflow.version,
            loaded.folder.display()
        )
    })
}

pub fn not_tuned(bundle: &Bundle, model: &str) -> Option<String> {
    let chosen = bundle.choose(model, None).ok()?;
    chosen.warns().then(|| {
        format!(
            "Not tuned for your model; it runs on the harness made for {}",
            chosen.harness.file.title
        )
    })
}

/// The item layouts of `bundle`, by name.
pub fn layouts(bundle: &Bundle) -> BTreeMap<String, String> {
    bundle
        .data
        .iter()
        .filter_map(|(path, bytes)| {
            let name = path.strip_prefix(ITEMS)?.strip_suffix(".json")?;
            Some((name.to_owned(), String::from_utf8_lossy(bytes).into_owned()))
        })
        .collect()
}

/// The chat as the run's person: what the run shows reaches the window as
/// the record's rows; a wait waits for the person's answer or Stop.
struct ChatPerson<'a> {
    tx: &'a Sender<FromRun>,
    waited: &'a Receiver<Waited>,
    cancel: &'a AtomicBool,
    wake: &'a (dyn Fn() + Send + Sync),
    /// Rows of the run already sent, and of each child run.
    sent: usize,
    child_sent: BTreeMap<u32, usize>,
    /// What the window was busy with when a call last waited for it.
    window: Option<String>,
}

impl ChatPerson<'_> {
    fn send(&self, news: FromPlugin) {
        let _ = self.tx.send(FromRun::Plugin(news));
        (self.wake)();
    }
}

impl Person for ChatPerson<'_> {
    // The rows carry what is shown and closed; an item's data, resolved,
    // follows them.
    fn show(&mut self, shown: &Shown<'_>) {
        if let Shown::Item { id, data, .. } = shown {
            self.send(FromPlugin::ItemData {
                id: *id,
                data: (*data).clone(),
            });
        }
    }

    fn close(&mut self, _id: u32) {}

    fn wait(&mut self, open: &[(u32, Open)]) -> Waited {
        self.send(FromPlugin::Waiting(
            open.iter().map(|(id, _)| *id).collect(),
        ));
        loop {
            match self.waited.recv_timeout(POLL) {
                // An answer to an item the run is past.
                Ok(Waited::Did { id, .. }) if !open.iter().any(|(o, _)| *o == id) => {}
                Ok(waited) => return waited,
                Err(RecvTimeoutError::Timeout) if self.cancel.load(Ordering::Relaxed) => {
                    return Waited::Stop;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Waited::Gone,
            }
        }
    }

    fn stepped(&mut self, run: &Run) {
        let rows = run.rows();
        if rows.len() > self.sent {
            let new = rows[self.sent..].to_vec();
            self.sent = rows.len();
            self.send(FromPlugin::Rows(new));
        }
    }

    fn model_event(&mut self, event: &sparksmith_assist::Event) {
        if let sparksmith_assist::Event::Warning(text) = event {
            self.send(FromPlugin::Note(text.clone()));
        }
    }

    fn child_started(&mut self, n: u32, bundle: &Bundle) {
        self.child_sent.insert(n, 0);
        self.send(FromPlugin::ChildStarted {
            n,
            layouts: layouts(bundle),
        });
    }

    fn window_busy(&mut self, why: &str) -> sparksmith_assist::engine::WindowWait {
        use sparksmith_assist::engine::WindowWait;
        if self.window.as_deref() != Some(why) {
            self.window = Some(why.to_owned());
            self.send(FromPlugin::Window(Some(why.to_owned())));
        }
        // A little while, with Stop watched; then the call is tried again.
        let until = std::time::Instant::now() + WINDOW_RETRY;
        while std::time::Instant::now() < until {
            if self.cancel.load(Ordering::Relaxed) {
                return WindowWait::Stop;
            }
            std::thread::sleep(POLL);
        }
        WindowWait::Retry
    }

    fn window_free(&mut self) {
        if self.window.take().is_some() {
            self.send(FromPlugin::Window(None));
        }
    }

    fn child_stepped(&mut self, n: u32, run: &Run) {
        let rows = run.rows();
        let sent = self.child_sent.entry(n).or_insert(0);
        if rows.len() > *sent {
            let new = rows[*sent..].to_vec();
            *sent = rows.len();
            self.send(FromPlugin::ChildRows { n, rows: new });
        }
    }
}

/// What a plugin run starts from: the workflow with its module, the inputs
/// its card gave, the chat's grant, the run's configuration and the folder
/// it is kept in.
pub struct PluginStart {
    pub loaded: Loaded,
    pub inputs: Map<String, Value>,
    pub grant: Grant,
    pub config: RunConfig,
    pub folder: Option<PathBuf>,
    /// The person's measurements log, in their data folder.
    pub log: Option<PathBuf>,
    /// The other plugins it may start as children (`sub`).
    pub children: Vec<Loaded>,
}

/// Run the plugin of `start` on the model `connect` reaches, on a thread
/// of its own. `wake` asks the window for a frame.
pub fn start_plugin_run(
    start: PluginStart,
    connect: Connect,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<RunJob, String> {
    let (tx, rx) = channel();
    let (waits, waited) = channel();
    let (answers, _) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let (control, _worker_control) = sparksmith_assist::chat::loop_control();
    let guided = Arc::new(AtomicBool::new(true));
    std::thread::Builder::new()
        .name("assistant-plugin-run".into())
        .spawn(sparksmith_core::library::standards::carried(move || {
            let stop = Cancel::from(Arc::clone(&flag));
            let mut person = ChatPerson {
                tx: &tx,
                waited: &waited,
                cancel: &flag,
                wake: wake.as_ref(),
                sent: 0,
                child_sent: BTreeMap::new(),
                window: None,
            };
            let outcome = stop.scope(|| {
                // The person's own harnesses for a shipped plugin go with it.
                let own = start.loaded.own_harnesses.clone();
                let bundle = Bundle::load(start.loaded, own.as_deref())?;
                // A child that cannot load is not offered; its parent's `sub`
                // of it is refused by name.
                let children: Vec<Bundle> = start
                    .children
                    .into_iter()
                    .filter_map(|loaded| {
                        let own = loaded.own_harnesses.clone();
                        Bundle::load(loaded, own.as_deref()).ok()
                    })
                    .collect();
                let layouts = layouts(&bundle);
                let documents = crate::run_blocks::Pages::from_inputs(&start.inputs);
                // Where the plugin comes from, when it is the person's copy,
                // then whether it is tuned for the model.
                let notes: Vec<String> = [
                    own_copy(&bundle.loaded),
                    not_tuned(&bundle, &start.config.profile.model),
                ]
                .into_iter()
                .flatten()
                .collect();
                let warning = (!notes.is_empty()).then(|| notes.join(". "));
                if let Some(folder) = &start.folder {
                    std::fs::create_dir_all(folder)
                        .and_then(|()| {
                            let kept = serde_json::json!({"title": bundle.loaded.workflow.title,
                                "layouts": layouts, "documents": documents, "warning": warning});
                            std::fs::write(
                                folder.join(crate::run_blocks::ITEMS_FILE),
                                kept.to_string(),
                            )
                        })
                        .map_err(|e| format!("{}: {e}", folder.display()))?;
                }
                person.send(FromPlugin::Started {
                    title: bundle.loaded.workflow.title.clone(),
                    layouts,
                    documents,
                    warning: warning.clone(),
                    folder: start.folder.clone(),
                });
                let mut backend = connect()?;
                run_plugin(
                    PluginRun {
                        bundle: &bundle,
                        inputs: start.inputs,
                        grant: start.grant,
                        config: &start.config,
                        named: None,
                        via: String::new(),
                        window: true,
                        keep: start.folder.as_deref(),
                        cache: None,
                        log: start.log.as_deref(),
                        children: &children,
                    },
                    backend.as_mut(),
                    &mut WindowDesk {
                        tx: &tx,
                        cancel: &flag,
                        wake: wake.as_ref(),
                    },
                    &mut person,
                    &flag,
                )
                .map_err(|e| e.to_string())
            });
            person.send(FromPlugin::Done(Box::new(outcome)));
        }))
        .map_err(|e| format!("could not start the run: {e}"))?;
    Ok(RunJob {
        rx,
        answers,
        cancel,
        control,
        guided,
        run: None,
        result_step: String::new(),
        waited: Some(waits),
        started_opening: 0,
        started_undo_len: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::workflow::load::{self, HostCatalog, Source};

    /// A run of the person's copy says so, with its version, the shipped
    /// version it runs in place of, and its folder; a shipped one says
    /// nothing of where it comes from.
    #[test]
    fn a_run_of_the_persons_copy_names_it() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/automation/tests/fixtures/workflows/test-step-runner");
        for (root, version) in [("shipped", "1.2"), ("user", "1.3")] {
            let to = temp.path().join(root).join("test-step-runner");
            std::fs::create_dir_all(&to)?;
            let manifest = std::fs::read_to_string(from.join("workflow.json"))?
                .replace("\"1.2\"", &format!("\"{version}\""));
            std::fs::write(to.join("workflow.json"), manifest)?;
            std::fs::copy(from.join("method.md"), to.join("method.md"))?;
        }
        let shipped = temp.path().join("shipped");
        let listed = load::list(
            Some(&shipped),
            Some(&temp.path().join("user")),
            &HostCatalog,
        );
        let loaded = listed
            .first()
            .and_then(|l| l.loaded.clone())
            .ok_or("not loaded")?;
        assert_eq!(loaded.source, Source::User);
        let note = own_copy(&loaded).unwrap_or_default();
        assert_eq!(
            note,
            format!(
                "Your copy, version 1.3 in place of the shipped 1.2, from {}",
                loaded.folder.display()
            )
        );
        let alone = load::list(Some(&shipped), None, &HostCatalog);
        let shipped_one = alone
            .first()
            .and_then(|l| l.loaded.clone())
            .ok_or("not loaded")?;
        assert_eq!(own_copy(&shipped_one), None);
        Ok(())
    }

    /// A call that waits for the busy window: the chat hears once what the
    /// window is busy with, the call is tried again by itself, Stop ends
    /// the wait, and the window's being free is said once.
    #[test]
    fn a_call_waiting_for_the_window_says_so_once_and_retries() {
        use sparksmith_assist::engine::WindowWait;
        let (tx, rx) = std::sync::mpsc::channel();
        let (_answer, waited) = std::sync::mpsc::channel();
        let cancel = AtomicBool::new(false);
        let wake = || {};
        let mut person = ChatPerson {
            tx: &tx,
            waited: &waited,
            cancel: &cancel,
            wake: &wake,
            sent: 0,
            child_sent: BTreeMap::new(),
            window: None,
        };
        let why = "A file operation or file question is open in the window";
        assert_eq!(person.window_busy(why), WindowWait::Retry);
        assert_eq!(person.window_busy(why), WindowWait::Retry);
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(person.window_busy(why), WindowWait::Stop);
        person.window_free();
        person.window_free();
        let news: Vec<Option<String>> = rx
            .try_iter()
            .filter_map(|n| match n {
                FromRun::Plugin(FromPlugin::Window(w)) => Some(w),
                _ => None,
            })
            .collect();
        assert_eq!(news, [Some(why.to_owned()), None]);
    }
}
