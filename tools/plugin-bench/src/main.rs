//! `sparksmith-plugin-bench`: measure a plugin's harness on a corpus with a
//! configured model (`docs/decision-engine.md`, "The bench").
//!
//! Each case of the corpus runs on a project of its own; a decision that
//! reaches the person is answered with the case's truth. The scores are
//! printed as a table (held cases as a total only) and as the harness's
//! results; with `--write-results yes` the results are written into the
//! harness, which then counts as tuned for the model until one of its
//! files changes. Model answers are kept by request in `--cache` (in the
//! output folder when it is not given), so a run after a change asks the
//! model only what changed. Nothing is uploaded.
use serde_json::Value;
use sparksmith_assist::engine::Bundle;
use sparksmith_assist::engine::bench::{
    Answers, CASE_FILE, Corpus, FolderCache, Measured, corpus_digest, results, run_corpus, table,
    write_results,
};
use sparksmith_assist::model::cli::{ModelFlags, connect, installed_workflow};
use sparksmith_assist::workflow;
use sparksmith_automation::Session;
use sparksmith_automation::cancel::Cancel;
use sparksmith_automation::session;
use sparksmith_core::Engine;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const BIN: &str = "sparksmith-plugin-bench";
const INTERRUPTED: i32 = 130;
const STOPPING: &str = "stopping: the run ends now, or at the end of the step it computes, and \
     what it made is saved. Ctrl-C again quits \
     without saving";

pub const USAGE: &str = "WORKFLOW --corpus DIR --out NEW_DIR [--harness NAME] [--cache DIR]
              [--write-results yes|no] [--answers truth|recommended] [--record FILE] [model flags]
                                   run a plugin on every case of a corpus with a configured model,
                                   score each decision against the case's truth, and print the
                                   harness's results; --write-results yes writes them into the harness;
                                   --answers recommended answers every card as it recommends itself
                                   (never with the truth), so a run goes on headless to its end";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> String {
    format!("usage: {BIN} {USAGE}")
}

fn print(value: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

fn stop_on_ctrl_c() -> Result<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("ctrl-c".into())
        .spawn(move || {
            runtime.block_on(async {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                flag.store(true, Ordering::Relaxed);
                let mut again = std::pin::pin!(tokio::signal::ctrl_c());
                let listening =
                    std::future::poll_fn(|cx| Poll::Ready(again.as_mut().poll(cx))).await;
                let quit = match listening {
                    Poll::Ready(pressed) => pressed,
                    Poll::Pending => {
                        eprintln!("{STOPPING}");
                        again.await
                    }
                };
                if quit.is_ok() {
                    std::process::exit(INTERRUPTED);
                }
            });
        })?;
    Ok(cancel)
}

fn user_session(mut engine: Engine) -> Session {
    let sources = session::sources::Sources::from_env().unwrap_or_else(|error| {
        eprintln!("library sources unavailable: {error}");
        session::sources::Sources::unavailable(error.to_string())
    });
    if let Err(error) = sparksmith_io::settings::configure_from_env(&mut engine) {
        eprintln!("settings unavailable: {error}");
    }
    Session::with_sources(engine, sources)
}

/// The cases of `corpus`: its folders that hold a case file, by name.
fn cases(corpus: &Path) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(corpus)
        .map_err(|e| format!("{}: {e}", corpus.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.join(CASE_FILE).is_file())
        .collect();
    found.sort();
    if found.is_empty() {
        return Err(format!(
            "{} holds no case: a case is a folder with {CASE_FILE}",
            corpus.display()
        )
        .into());
    }
    Ok(found)
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{}", usage());
        return Ok(());
    }
    let Some((id, rest)) = args.split_first() else {
        return Err(usage().into());
    };

    let shipped = sparksmith_io::standards::shipped_context()?;
    let _context = shipped.enter();
    sparksmith_io::new_project::shipped()?;

    let (mut corpus, mut out, mut cache) = (PathBuf::new(), PathBuf::new(), None);
    let (mut harness, mut write) = (None, false);
    let mut answering = Answers::Truth;
    let mut model = ModelFlags::default();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))?
            .clone();
        match flag.as_str() {
            "--corpus" => corpus = PathBuf::from(value),
            "--out" => out = PathBuf::from(value),
            "--cache" => cache = Some(PathBuf::from(value)),
            "--harness" => harness = Some(value),
            "--answers" => {
                answering = match value.as_str() {
                    "truth" => Answers::Truth,
                    "recommended" => Answers::Recommended,
                    _ => return Err(format!("{flag} is truth or recommended").into()),
                };
            }
            "--write-results" => {
                write = match value.as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(format!("{flag} is yes or no").into()),
                };
            }
            other => {
                if !model.take(other, value)? {
                    return Err(format!("unknown option {other}\n{}", usage()).into());
                }
            }
        }
    }
    if corpus.as_os_str().is_empty() || out.as_os_str().is_empty() {
        return Err(usage().into());
    }
    if out.try_exists()? {
        return Err(format!("{} exists; choose a new output folder", out.display()).into());
    }
    let record = model.record.clone();
    let (config, connection) = model.configure()?;
    let loaded = installed_workflow(id)?;
    let own = sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| {
            workflow::load::user_folder(&dirs.config)
                .join(id)
                .join(workflow::plugin::HARNESSES_FOLDER)
        })
        .filter(|folder| folder.is_dir());
    let bundle = Bundle::load(loaded, own.as_deref())?;
    let chosen = bundle.choose(&config.profile.model, harness.as_deref())?;
    let folders = cases(&corpus)?;
    std::fs::create_dir_all(&out)?;
    let mut answers = FolderCache::new(&cache.unwrap_or_else(|| out.join("answers")))?;
    let (connected, _) = connect(&config, &connection)?;
    let mut backend: Box<dyn sparksmith_assist::model::ModelBackend> = match record {
        Some(path) => {
            if path.try_exists()? {
                return Err(format!("{} exists; choose a new file", path.display()).into());
            }
            Box::new(sparksmith_assist::model::record::Recording::new(
                connected, path,
            ))
        }
        None => connected,
    };
    let cancel = stop_on_ctrl_c()?;
    let mut fresh = || -> sparksmith_assist::Result<Session> {
        let context = sparksmith_core::library::standards::Context::current()
            .map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        let engine = sparksmith_io::new_project::run_engine(&context)
            .map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        Ok(user_session(engine))
    };
    let log = sparksmith_io::settings::UserDirs::data_from_env()
        .ok()
        .map(|data| data.join(sparksmith_assist::engine::measure::LOG_FILE));
    let scores = Cancel::from(Arc::clone(&cancel)).scope(|| {
        run_corpus(
            &Corpus {
                bundle: &bundle,
                config: &config,
                named: harness.as_deref(),
                grant: config.reach.grant(),
                cases: &folders,
                out: Some(&out),
                log: log.as_deref(),
                answers: answering,
            },
            backend.as_mut(),
            &mut fresh,
            Some(&mut answers),
            &cancel,
        )
    })?;
    eprint!("{}", table(&scores));
    eprintln!(
        "model requests: {} asked, {} answered from the cache",
        answers.misses, answers.hits
    );
    if chosen.warns() {
        eprintln!(
            "the plugin has no harness for {}: it ran on {}",
            config.profile.model, chosen.harness.file.name
        );
    }
    let name = corpus
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("corpus");
    let digest = corpus_digest(name, &folders)?;
    let measured = results(
        &bundle,
        chosen.harness,
        &Measured {
            model: &config.profile.model,
            context_tokens: config.profile.capabilities.context_tokens,
            vision: config.profile.capabilities.vision,
            corpus: &digest,
            day: &sparksmith_assist::engine::measure::today(),
        },
        &scores,
    );
    print(&serde_json::to_value(&measured)?)?;
    if write {
        let folder = match (&own, chosen.harness.own) {
            (Some(own), true) => own.join(&chosen.harness.file.name),
            _ => bundle
                .loaded
                .folder
                .join(workflow::plugin::HARNESSES_FOLDER)
                .join(&chosen.harness.file.name),
        };
        write_results(&folder, &measured)?;
        eprintln!(
            "results: {}",
            folder.join(workflow::plugin::RESULTS_FILE).display()
        );
    }
    Ok(())
}
