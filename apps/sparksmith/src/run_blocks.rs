//! A plugin run as one block of the chat (`docs/design/decision-engine.md`
//! §4.3–§4.5, slice E4).
//!
//! A block is built from the run's record alone: each row's event and
//! requests ([`RunBlock::apply`]). The same rows come from a run that is
//! going on (`crate::assistant::plugin_worker`) and from a run's folder
//! read back ([`RunBlock::from_folder`]), so a finished run draws again as
//! it was, read-only, saying why.
//!
//! - **While it runs** the block is open: every step in order, the items
//!   that wait, Stop.
//! - **When it is done** it folds to one line, the plugin's summary, with
//!   Undo run; it opens to every step: each item, each model request with
//!   what it was given and what it answered, each call.
//! - **A child run** is a block inside its parent's.
//! - **Every item** can open larger, in a pane over the workspace, and go
//!   back; an item the plugin places in the `window` opens there. It is
//!   the same item with the same state, so it answers the same in either
//!   place, and it is drawn in one place at a time.
use crate::assistant::{detail, disclosure, disclosure_step, labels};
use serde_json::{Value, json};
use sparksmith_assist::documents::PagePixels;
use sparksmith_assist::engine::{CHILD_IDS, RECORD_FILE, RUN_FILE, StepRow, Waited};
use sparksmith_core::Engine;
use sparksmith_generator_abi::step::{Decision, Event, Outcome, Request, Usage, Waits};
use sparksmith_ui::chat_cards::{
    self, CardKey, CardRowTone, CardVariant, ChipTone, FooterButton, StepState,
};
use sparksmith_ui::items::{self, ItemAnswer, ItemEvent, ItemLayout, ItemState, LedgerRow};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, type_face};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// What a run's folder holds beside the engine's files: the plugin's title
/// and its item layouts by name, so its items draw without the plugin.
pub const ITEMS_FILE: &str = "items.json";
/// The place that opens an item larger.
const PLACE_WINDOW: &str = "window";
/// Most rows a block reads from a run's record.
const MAX_ROWS: usize = 100_000;
/// Characters of a call's or a model request's text a step shows.
const DETAIL_CHARS: usize = 4_000;

/// The layout every decision is drawn with: the question over its
/// candidates, one to choose.
const DECISION_LAYOUT: &str = r#"{"format": 1, "name": "decision",
    "title_at": "/question", "parts": [{"part": "options", "id": "choice", "at": "/candidates"}],
    "actions": [{"id": "choose", "title": "Choose", "primary": true}]}"#;

/// What the person did in a block, for the window to carry out.
#[derive(Clone, Debug, PartialEq)]
pub enum RunAction {
    /// An answer, an input or Stop for the run of block `key`.
    Waited {
        key: u64,
        waited: Waited,
    },
    Stop {
        key: u64,
    },
    UndoRun {
        key: u64,
    },
    /// Open the Pre-Publish Visual Preview Modal for a waiting `part.publish` decision.
    ReviewPublish {
        key: u64,
        id: u32,
    },
}

/// One item or decision of a run, as shown.
struct Shown {
    id: u32,
    /// The layout's name; empty for a decision.
    layout: String,
    data: Value,
    waits: Waits,
    place: String,
    state: ItemState,
    /// The action it was answered with.
    answered: Option<String>,
    /// The plugin closed it.
    closed: bool,
    decision: bool,
    /// The decision's kind (e.g. `"part.publish"`); empty for non-decisions.
    decision_kind: String,
    /// The recommended candidate value from `Request::Decide` (e.g. `"keep"` or `"publish"`).
    recommended: String,
}

/// Summary and warning payload for a waiting `part.publish` gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishGateInfo {
    pub item_id: u32,
    pub question: String,
    pub publish_summary: String,
    pub recommended: String,
    pub warnings: Vec<String>,
}

/// Extracted unresolved review warnings for a `Request::Decide` card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DecisionWarnings {
    /// True when the decision carries unresolved warnings or recommends `"keep"`.
    pub has_warnings: bool,
    /// Formatted high-contrast warning lines (code, count, example per draft).
    pub lines: Vec<String>,
}

/// One step of the run, in order.
enum Step {
    Item(u32),
    Model {
        prompt: String,
        given: String,
        answered: Option<String>,
    },
    Call {
        entry: String,
        params: String,
        reply: Option<(String, bool)>,
    },
    Child(usize),
    Note(String),
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ending {
    outcome: Outcome,
    summary: String,
}

/// One plugin run in the chat.
pub struct RunBlock {
    pub title: String,
    layouts: BTreeMap<String, Result<ItemLayout, String>>,
    items: BTreeMap<u32, Shown>,
    steps: Vec<Step>,
    /// The items and decisions the run waits on now.
    waiting: BTreeSet<u32>,
    /// What the window is busy with while a call of the run waits for it
    /// (the window asks a question, opens or saves a file): the run goes
    /// on by itself once it is free.
    pub window: Option<String>,
    /// A run is going on behind the block.
    pub live: bool,
    ended: Option<Ending>,
    failed: Option<String>,
    /// The person folded or opened it; `None`: open while it runs.
    folded: Option<bool>,
    /// Model and call steps opened, by index.
    opened: BTreeSet<usize>,
    children: Vec<RunBlock>,
    /// Calls and child runs by request id, for their answers.
    calls: BTreeMap<u32, usize>,
    /// Undo run is offered: the run changed the design in this window.
    pub undo: bool,
    ledger: Vec<LedgerRow>,
    /// The folder the run is kept in.
    pub folder: Option<PathBuf>,
    /// The labels of the undo steps its checkpoints opened.
    pub labels: Vec<String>,
    /// The pages its excerpts cite, from the documents it was given.
    pub pages: Pages,
    /// What its model requests used: requests, prompt and output tokens.
    pub used: Usage,
    /// When the run behind it started, in this window.
    pub started: Option<std::time::Instant>,
    /// "Not tuned for your model; …": shown under the block's line, open
    /// or folded.
    pub warning: Option<String>,
    /// The waiting item the chat last brought into view at its top.
    revealed: Option<u32>,
}

impl RunBlock {
    /// A block for a run starting now.
    pub fn new(title: &str) -> Self {
        Self {
            title: title.to_owned(),
            layouts: BTreeMap::new(),
            items: BTreeMap::new(),
            steps: Vec::new(),
            waiting: BTreeSet::new(),
            window: None,
            live: true,
            ended: None,
            failed: None,
            folded: None,
            opened: BTreeSet::new(),
            children: Vec::new(),
            calls: BTreeMap::new(),
            undo: false,
            ledger: Vec::new(),
            folder: None,
            labels: Vec::new(),
            pages: Pages::default(),
            warning: None,
            used: Usage::default(),
            started: None,
            revealed: None,
        }
    }

    /// The plugin's item layouts, by name, as their text.
    pub fn set_layouts(&mut self, layouts: &BTreeMap<String, String>) {
        self.layouts = layouts
            .iter()
            .map(|(name, text)| {
                let origin = format!("data/items/{name}.json");
                (name.clone(), items::load(text, &origin))
            })
            .collect();
    }

    /// A run read back from its folder: the record's rows, the kept run's
    /// end and the layouts kept beside them. Nothing runs behind it.
    pub fn from_folder(folder: &Path) -> Result<Self, String> {
        let read = |name: &str| {
            std::fs::read_to_string(folder.join(name))
                .map_err(|e| format!("{}: {e}", folder.join(name).display()))
        };
        let kept: Value =
            serde_json::from_str(&read(ITEMS_FILE)?).map_err(|e| format!("{ITEMS_FILE}: {e}"))?;
        let mut block = Self::new(kept["title"].as_str().unwrap_or("Plugin run"));
        block.live = false;
        let layouts: BTreeMap<String, String> =
            serde_json::from_value(kept["layouts"].clone()).unwrap_or_default();
        block.set_layouts(&layouts);
        let documents: BTreeMap<String, PathBuf> =
            serde_json::from_value(kept["documents"].clone()).unwrap_or_default();
        block.pages.set_documents(documents);
        block.pages.set_folder(Some(folder.to_path_buf()));
        block.warning = kept["warning"].as_str().map(str::to_owned);
        for line in read(RECORD_FILE)?.lines().take(MAX_ROWS) {
            let row: Value =
                serde_json::from_str(line).map_err(|e| format!("{RECORD_FILE}: {e}"))?;
            if row["record"] != "step" {
                continue;
            }
            let row: StepRow =
                serde_json::from_value(row).map_err(|e| format!("{RECORD_FILE}: {e}"))?;
            block.apply(&row);
        }
        let run = read(RUN_FILE)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        // What the run held by handle, put into each item as the live run
        // showed it: the record keeps the data as the plugin wrote it.
        if let Some(blobs) = run.as_ref().and_then(|run| {
            serde_json::from_value::<sparksmith_assist::engine::Blobs>(run["run"]["blobs"].clone())
                .ok()
        }) {
            block.put_held(&blobs);
        }
        // The kept run says how it ended when its rows were cut short.
        if block.ended.is_none()
            && let Some(run) = run
            && let Ok(ended) = serde_json::from_value::<sparksmith_assist::engine::Ended>(
                run["run"]["ended"].clone(),
            )
        {
            block.ended = Some(Ending {
                outcome: ended.outcome,
                summary: ended.summary,
            });
        }
        Ok(block)
    }

    /// Each item's data with what the run held by handle put in (a
    /// `{"$ref": handle, "at"?: pointer}` object), for every item and
    /// every kind of cell. A handle the run no longer holds leaves the item
    /// as the plugin wrote it.
    fn put_held(&mut self, blobs: &sparksmith_assist::engine::Blobs) {
        for item in self.items.values_mut() {
            if let Ok(data) = blobs.resolve(&item.data, &Value::Null) {
                item.data = data;
            }
        }
    }

    /// One row of the record: the event the step was given, then what it
    /// asked for.
    pub fn apply(&mut self, row: &StepRow) {
        self.event(&row.event);
        for request in &row.requests {
            self.request(request);
        }
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Reply {
                id, view, refusal, ..
            } => {
                let reply = match refusal {
                    Some(refusal) => (format!("{}: {}", refusal.code, refusal.message), false),
                    None => (view.clone(), true),
                };
                if let Some(Step::Call { reply: slot, .. }) =
                    self.calls.get(id).and_then(|at| self.steps.get_mut(*at))
                {
                    *slot = Some(reply);
                }
            }
            Event::Model {
                id,
                answers,
                refusals,
                usage,
                ..
            } => {
                self.used.requests = self.used.requests.saturating_add(usage.requests);
                self.used.input_tokens = self.used.input_tokens.saturating_add(usage.input_tokens);
                self.used.output_tokens =
                    self.used.output_tokens.saturating_add(usage.output_tokens);
                let mut text = answers.join("\n");
                for refusal in refusals {
                    text.push_str(&format!("\nrefused: {}: {}", refusal.code, refusal.message));
                }
                if let Some(Step::Model { answered, .. }) =
                    self.calls.get(id).and_then(|at| self.steps.get_mut(*at))
                {
                    *answered = Some(text);
                }
            }
            Event::Answer { id, action, values } => {
                let values = serde_json::from_str(values).unwrap_or(Value::Null);
                let mut note_answer = None;
                if let Some(item) = self.items.get_mut(id) {
                    item.answered = Some(action.clone());
                    if !item.decision
                        && let Ok(answer) = serde_json::from_value::<ItemAnswer>(values.clone())
                    {
                        item.state.answer = answer;
                    }
                    if item.decision
                        && let Some(value) = values["value"].as_str()
                    {
                        item.state.answer.chosen =
                            BTreeMap::from([("choice".to_owned(), vec![value.to_owned()])]);
                    }
                    note_answer = human_answer_summary(item, action);
                }
                self.waiting.remove(id);
                let title = self.item_title(*id);
                let summary = note_answer.unwrap_or_else(|| format_action_word(action));
                self.steps.push(Step::Note(format!("{title}: {summary}")));
            }
            Event::Child {
                id,
                outcome,
                result,
                ..
            } => {
                if let Some(Step::Child(child)) =
                    self.calls.get(id).and_then(|at| self.steps.get(*at))
                    && let Some(child) = self.children.get_mut(*child)
                {
                    child.live = false;
                    child.ended = Some(Ending {
                        outcome: *outcome,
                        summary: result.clone(),
                    });
                }
            }
            Event::Cancel => self.steps.push(Step::Note("Stopped by the person".into())),
            Event::Start { .. }
            | Event::Input { .. }
            | Event::Signal { .. }
            | Event::Changed { .. }
            | Event::Resume => {}
        }
    }

    fn request(&mut self, request: &Request) {
        match request {
            Request::Call {
                id, entry, params, ..
            } => {
                self.calls.insert(*id, self.steps.len());
                self.steps.push(Step::Call {
                    entry: entry.clone(),
                    params: params.clone(),
                    reply: None,
                });
            }
            Request::Data { id, file, .. } => {
                self.calls.insert(*id, self.steps.len());
                self.steps.push(Step::Call {
                    entry: format!("data {file}"),
                    params: String::new(),
                    reply: None,
                });
            }
            Request::Model {
                id,
                prompt,
                values,
                context,
                ..
            } => {
                self.calls.insert(*id, self.steps.len());
                let mut given = values.clone();
                for part in context {
                    given.push('\n');
                    given.push_str(part);
                }
                self.steps.push(Step::Model {
                    prompt: prompt.clone(),
                    given,
                    answered: None,
                });
            }
            Request::Item {
                id,
                layout,
                data,
                waits,
                place,
            } => {
                let data = serde_json::from_str(data).unwrap_or(Value::Null);
                match self.items.get_mut(id) {
                    // The same item with new data: its state stays.
                    Some(item) => {
                        item.data = data;
                        item.place = place.clone();
                    }
                    None => {
                        self.items.insert(
                            *id,
                            Shown {
                                id: *id,
                                layout: layout.clone(),
                                data,
                                waits: *waits,
                                place: place.clone(),
                                state: ItemState::default(),
                                answered: None,
                                closed: false,
                                decision: false,
                                decision_kind: String::new(),
                                recommended: String::new(),
                            },
                        );
                        self.steps.push(Step::Item(*id));
                    }
                }
            }
            Request::Decide {
                id,
                decision,
                recommended,
            } => {
                let mut state = ItemState::default();
                if !recommended.is_empty() {
                    state
                        .answer
                        .chosen
                        .insert("choice".into(), vec![recommended.clone()]);
                }
                self.items.insert(
                    *id,
                    Shown {
                        id: *id,
                        layout: String::new(),
                        data: decision_data(decision),
                        waits: Waits::Once,
                        place: String::new(),
                        state,
                        answered: None,
                        closed: false,
                        decision: true,
                        decision_kind: decision.kind.clone(),
                        recommended: recommended.clone(),
                    },
                );
                self.steps.push(Step::Item(*id));
            }
            Request::Sub { id, plugin, .. } => {
                self.calls.insert(*id, self.steps.len());
                let mut child = Self::new(plugin);
                child.live = self.live;
                self.children.push(child);
                self.steps.push(Step::Child(self.children.len() - 1));
            }
            Request::Close { id } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.closed = true;
                }
                self.waiting.remove(id);
            }
            Request::Record { decisions } => {
                for decision in decisions {
                    let row = LedgerRow {
                        id: decision.id.clone(),
                        group: decision.kind.clone(),
                        title: decision.question.clone(),
                        status: serde_json::to_value(decision.status)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_default(),
                    };
                    match self.ledger.iter_mut().find(|r| r.id == row.id) {
                        Some(kept) => *kept = row,
                        None => self.ledger.push(row),
                    }
                }
            }
            Request::Checkpoint { label } => {
                self.labels.push(label.clone());
                self.steps.push(Step::Note(label.clone()));
            }
            Request::Done {
                outcome, summary, ..
            } => {
                self.ended = Some(Ending {
                    outcome: *outcome,
                    summary: summary.clone(),
                });
                self.waiting.clear();
            }
            Request::Listen { .. } => {}
        }
    }

    /// The items and decisions the run waits on now: its own, and each
    /// child run's under the ids from `n * CHILD_IDS` (child `n` is the
    /// block of the run's `n`th child, from 1).
    pub fn set_waiting(&mut self, ids: &[u32]) {
        let child = |id: u32| (id / CHILD_IDS) as usize;
        self.waiting = ids.iter().copied().filter(|id| child(*id) == 0).collect();
        for (k, block) in self.children.iter_mut().enumerate() {
            block.waiting = ids
                .iter()
                .copied()
                .filter(|id| child(*id) == k + 1)
                .collect();
        }
    }

    /// Item `id`'s data as the run showed it, what it held by handle put in:
    /// the run's own item, or a child run's.
    pub fn set_item_data(&mut self, id: u32, data: Value) {
        if let Some(item) = self.items.get_mut(&id) {
            item.data = data;
            return;
        }
        for child in &mut self.children {
            if child.items.contains_key(&id) {
                child.set_item_data(id, data);
                return;
            }
        }
    }

    /// Child run `n`'s item layouts.
    pub fn child_layouts(&mut self, n: u32, layouts: &BTreeMap<String, String>) {
        if let Some(block) = n
            .checked_sub(1)
            .and_then(|k| self.children.get_mut(k as usize))
        {
            block.set_layouts(layouts);
        }
    }

    /// Child run `n`'s record rows, each id moved to the child's own range
    /// so its items are answered under the ids the run waits on.
    pub fn apply_child(&mut self, n: u32, rows: &[StepRow]) {
        let Some(block) = n
            .checked_sub(1)
            .and_then(|k| self.children.get_mut(k as usize))
        else {
            return;
        };
        let offset = n.saturating_mul(CHILD_IDS);
        for row in rows {
            if let Some(row) = shifted(row, offset) {
                block.apply(&row);
            }
        }
    }

    /// The run behind the block is over: how it ended when the record does
    /// not say (`failed`), and whether Undo run is offered.
    pub fn finish(&mut self, failed: Option<String>, undo: bool) {
        self.live = false;
        self.waiting.clear();
        if self.ended.is_none() {
            self.failed = failed;
        }
        self.undo = undo;
    }

    /// Something the person should know, as a step.
    pub fn note(&mut self, text: &str) {
        self.steps.push(Step::Note(text.to_owned()));
    }

    /// The summary the plugin ended with.
    pub fn summary(&self) -> Option<&str> {
        self.ended.as_ref().map(|e| e.summary.as_str())
    }

    /// The items the block shows, in the order they appeared.
    pub fn item_ids(&self) -> Vec<u32> {
        self.steps
            .iter()
            .filter_map(|s| match s {
                Step::Item(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// Details of a waiting `part.publish` decision item `id`: its question,
    /// publish-set summary quote, recommended option, and unresolved warnings.
    pub fn publish_target(&self, id: u32) -> Option<PublishGateInfo> {
        if !self.live || !self.waiting.contains(&id) {
            return None;
        }
        let item = self.items.get(&id)?;
        if !item.decision
            || item.decision_kind != crate::app::part_publish_modal::KIND_PUBLISH
            || item.answered.is_some()
            || item.closed
        {
            return None;
        }
        let question = item.data["question"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let publish_summary = item.data["candidates"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["value"] == "publish")
            .and_then(|c| c["evidence"].as_array())
            .into_iter()
            .flatten()
            .find(|e| {
                e["reference"] == "component.check"
                    && e["quote"]
                        .as_str()
                        .is_some_and(|q| labels::summarize_publish_note(q).is_some())
            })
            .or_else(|| {
                item.data["candidates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|c| c["value"] == "publish")
                    .and_then(|c| c["evidence"].as_array())
                    .into_iter()
                    .flatten()
                    .find(|e| e["reference"] == "component.check")
            })
            .and_then(|e| e["quote"].as_str())
            .unwrap_or_default()
            .to_owned();
        let extracted =
            extract_decision_warnings(&item.decision_kind, &item.data, &item.recommended);
        Some(PublishGateInfo {
            item_id: id,
            question,
            publish_summary,
            recommended: item.recommended.clone(),
            warnings: extracted.lines,
        })
    }

    /// The currently waiting `part.publish` decision item of this block, if any.
    pub fn waiting_publish(&self) -> Option<PublishGateInfo> {
        self.waiting
            .iter()
            .rev()
            .find_map(|&id| self.publish_target(id))
    }

    fn layout(&self, item: &Shown) -> Result<ItemLayout, String> {
        if item.decision {
            return items::load(DECISION_LAYOUT, "decision");
        }
        match self.layouts.get(&item.layout) {
            Some(Ok(layout)) => Ok(layout.clone()),
            Some(Err(why)) => Err(why.clone()),
            None => Err(format!(
                "The plugin that made this item has no layout {}",
                item.layout
            )),
        }
    }

    fn item_title(&self, id: u32) -> String {
        let Some(item) = self.items.get(&id) else {
            return format!("Item {id}");
        };
        match self.layout(item) {
            Ok(layout) => match &layout.title_at {
                Some(at) => sparksmith_items::shown(item.data.pointer(at).unwrap_or(&Value::Null)),
                None => layout.title,
            },
            Err(_) => item.layout.clone(),
        }
    }

    /// Why `item` takes no answer now, or `None` while it does.
    fn closed(&self, item: &Shown) -> Option<String> {
        if let Some(action) = &item.answered {
            if let Some(chosen) = human_answer_summary(item, action) {
                return Some(format!("Chosen: {chosen}"));
            }
            return Some(format_action_word(action));
        }
        if item.closed {
            return Some("Closed by the plugin".into());
        }
        if self.live {
            return None;
        }
        Some(
            match (&self.ended, &self.failed) {
                (Some(e), _) if e.outcome == Outcome::Cancelled => "This run was stopped",
                (Some(e), _) if e.outcome == Outcome::Failed => "This run failed",
                (Some(_), _) => "This run has ended",
                (None, Some(_)) => "This run failed",
                (None, None) => "This run is not running",
            }
            .into(),
        )
    }

    /// Whether the block shows its steps.
    fn open(&self) -> bool {
        self.folded.map_or(self.live, |folded| !folded)
    }

    /// The block's one line: how far it is, or how it ended.
    pub fn line(&self) -> String {
        match (&self.ended, &self.failed) {
            (Some(ending), _) if ending.outcome == Outcome::Partial => {
                if ending.summary.starts_with("Partial") {
                    ending.summary.clone()
                } else {
                    format!("Partial · {}", ending.summary)
                }
            }
            (Some(ending), _) => ending.summary.clone(),
            (None, Some(why)) => format!("failed: {why}"),
            (None, None) if self.live => {
                if self.window.is_some() {
                    "waiting for you to answer the window's question".into()
                } else if self.waiting.is_empty() {
                    "running".into()
                } else {
                    "waits for you".into()
                }
            }
            (None, None) => "not running".into(),
        }
    }
}

/// A decision as the standard options item's data.
fn decision_data(decision: &Decision) -> Value {
    json!({"question": decision.question, "candidates": decision.candidates})
}

/// `text` cut to [`DETAIL_CHARS`].
fn cut(text: &str) -> String {
    match text.char_indices().nth(DETAIL_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Pixels on the long side of a page an excerpt shows.
const PAGE_PIXELS: f32 = 1400.0;

/// One page an excerpt cites, as the window has it.
enum Page {
    Rendering,
    Ready(egui::TextureHandle),
    Failed,
}

/// A page rendered off the UI thread, waiting to become a texture.
type Rendered = ((String, u32), Result<PagePixels, String>);

/// The pages a run's excerpts cite: rendered from the documents the run was
/// given, off the UI thread, and kept as textures. A page of a document the
/// run was not given, or one that cannot be rendered, is not shown; the
/// excerpt then shows its citation and quoted words.
#[derive(Default)]
pub struct Pages {
    /// Each document by the title the run's evidence names it by
    /// (`documents::file_title`).
    documents: BTreeMap<String, PathBuf>,
    shown: RefCell<BTreeMap<(String, u32), Page>>,
    done: Arc<Mutex<Vec<Rendered>>>,
    /// The run's folder, whose kept run (`run.json`) holds its blobs: the
    /// pictures an `image` part names by handle (`blob:7`).
    folder: Option<PathBuf>,
    pictures: RefCell<BTreeMap<String, Picture>>,
    decoded: Arc<Mutex<Vec<Decoded>>>,
}

/// One picture a run's blob holds, as the window has it.
enum Picture {
    Reading,
    Ready(egui::TextureHandle, String),
    Missing,
}

/// A blob read and decoded off the UI thread: its handle, and the picture
/// with the words that name it.
type Decoded = (String, Result<(egui::ColorImage, String), String>);

/// Largest blob picture decoded, in bytes of PNG: the bound a run holds
/// a picture to.
const MAX_PICTURE_BYTES: usize = sparksmith_assist::engine::held::MAX_PICTURE_BYTES;
/// Largest run file read when looking up a picture blob.
const MAX_RUN_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Largest decoded PNG side length, matching help-sheet media limits.
const MAX_PICTURE_DIM: u32 = 4096;
/// Largest pixel buffer allocated while decoding a PNG blob.
const MAX_PICTURE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// The picture in the blob `handle` of the run kept at `run_file`: an
/// object with `media_type` `image/png` and base64 `data` (as
/// `assist.document_page` replies), named by its `text` or `title`.
fn read_picture(run_file: &Path, handle: &str) -> Result<(egui::ColorImage, String), String> {
    use base64::Engine as _;
    use std::io::Read as _;
    let file = std::fs::File::open(run_file).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    file.take(MAX_RUN_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_RUN_FILE_BYTES {
        return Err(format!(
            "run file exceeds {} MiB limit",
            MAX_RUN_FILE_BYTES / (1024 * 1024)
        ));
    }
    let kept: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let blob = &kept["run"]["blobs"]["held"][handle];
    if blob["media_type"] != "image/png" {
        return Err(format!("{handle} holds no PNG picture"));
    }
    let data = blob["data"].as_str().ok_or("no data")?;
    if data.len() > MAX_PICTURE_BYTES * 4 / 3 + 4 {
        return Err(format!("{handle} is larger than a picture may be"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_PICTURE_BYTES {
        return Err(format!("{handle} is larger than a picture may be"));
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PICTURE_DIM);
    limits.max_image_height = Some(MAX_PICTURE_DIM);
    limits.max_alloc = Some(MAX_PICTURE_ALLOC_BYTES);
    reader.limits(limits);
    let image = reader.decode().map_err(|e| e.to_string())?.into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let picture = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    let name = blob["title"]
        .as_str()
        .or_else(|| blob["text"].as_str())
        .map_or_else(|| format!("The picture {handle}"), str::to_owned);
    Ok((picture, name))
}

impl Pages {
    /// The documents among a run's `inputs`: every PDF a list of paths names.
    pub fn from_inputs(inputs: &serde_json::Map<String, Value>) -> BTreeMap<String, PathBuf> {
        inputs
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .filter(|path| {
                path.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            })
            .map(|path| (sparksmith_assist::documents::file_title(&path), path))
            .collect()
    }

    pub fn set_documents(&mut self, documents: BTreeMap<String, PathBuf>) {
        self.documents = documents;
    }

    /// The folder the run is kept in, whose blobs hold its pictures.
    pub fn set_folder(&mut self, folder: Option<PathBuf>) {
        self.folder = folder;
    }

    /// The picture the run's blob `handle` holds (`blob:7`), once read; asked
    /// for the first time it is read off the UI thread from the kept run.
    /// Any other handle, or a blob that is no PNG picture, is `None`.
    pub(crate) fn image(
        &self,
        ui: &egui::Ui,
        handle: &str,
    ) -> Option<(egui::TextureId, egui::Vec2, String)> {
        if !handle.starts_with("blob:") {
            return None;
        }
        let run_file = self.folder.as_ref()?.join(RUN_FILE);
        let mut pictures = self.pictures.try_borrow_mut().ok()?;
        let finished =
            std::mem::take(&mut *self.decoded.lock().unwrap_or_else(PoisonError::into_inner));
        for (key, decoded) in finished {
            let picture = match decoded {
                Ok((image, name)) => {
                    let texture = ui.ctx().load_texture(
                        format!("run-picture-{key}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    Picture::Ready(texture, name)
                }
                Err(_) => Picture::Missing,
            };
            pictures.insert(key, picture);
        }
        match pictures.get(handle) {
            Some(Picture::Ready(texture, name)) => {
                Some((texture.id(), texture.size_vec2(), name.clone()))
            }
            Some(Picture::Reading | Picture::Missing) => None,
            None => {
                pictures.insert(handle.to_owned(), Picture::Reading);
                let key = handle.to_owned();
                let done = Arc::clone(&self.decoded);
                let ctx = ui.ctx().clone();
                let spawned = std::thread::Builder::new()
                    .name("run-picture".into())
                    .spawn(move || {
                        let decoded = read_picture(&run_file, &key);
                        done.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((key, decoded));
                        ctx.request_repaint();
                    });
                if spawned.is_err() {
                    pictures.insert(handle.to_owned(), Picture::Missing);
                }
                None
            }
        }
    }

    /// The pictures read and shown as textures.
    #[cfg(test)]
    pub fn pictures_ready(&self) -> usize {
        self.pictures.try_borrow().map_or(0, |p| {
            p.values()
                .filter(|p| matches!(p, Picture::Ready(..)))
                .count()
        })
    }

    /// The pages rendered and shown as textures.
    #[cfg(test)]
    pub fn ready(&self) -> usize {
        self.shown.try_borrow().map_or(0, |s| {
            s.values().filter(|p| matches!(p, Page::Ready(_))).count()
        })
    }

    /// The page `evidence` cites, once rendered; asked for the first time,
    /// it starts rendering and the window is asked for a frame when done.
    pub(crate) fn page(
        &self,
        ui: &egui::Ui,
        evidence: &Value,
    ) -> Option<(egui::TextureId, egui::Vec2)> {
        let title = evidence["reference"].as_str()?;
        let page = evidence["page"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())?;
        let path = self.documents.get(title)?;
        let mut shown = self.shown.try_borrow_mut().ok()?;
        let finished =
            std::mem::take(&mut *self.done.lock().unwrap_or_else(PoisonError::into_inner));
        for (key, rendered) in finished {
            let page = match rendered {
                Ok(pixels) => {
                    let size = [pixels.width as usize, pixels.height as usize];
                    let image = egui::ColorImage::from_rgba_premultiplied(size, &pixels.rgba);
                    let name = format!("run-page-{}-{}", key.0, key.1);
                    Page::Ready(
                        ui.ctx()
                            .load_texture(name, image, egui::TextureOptions::LINEAR),
                    )
                }
                Err(_) => Page::Failed,
            };
            shown.insert(key, page);
        }
        let key = (title.to_owned(), page);
        match shown.get(&key) {
            Some(Page::Ready(texture)) => Some((texture.id(), texture.size_vec2())),
            Some(Page::Rendering | Page::Failed) => None,
            None => {
                shown.insert(key.clone(), Page::Rendering);
                let path = path.clone();
                let done = Arc::clone(&self.done);
                let ctx = ui.ctx().clone();
                let spawned =
                    std::thread::Builder::new()
                        .name("run-page".into())
                        .spawn(move || {
                            let rendered = std::fs::read(&path)
                                .map_err(|e| e.to_string())
                                .and_then(|bytes| {
                                    sparksmith_assist::documents::render_page_pixels(
                                        Arc::new(bytes),
                                        page,
                                        PAGE_PIXELS,
                                    )
                                });
                            done.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push((key, rendered));
                            ctx.request_repaint();
                        });
                if spawned.is_err() {
                    shown.insert((title.to_owned(), page), Page::Failed);
                }
                None
            }
        }
    }
}

/// The chat's run blocks, by key.
#[derive(Default)]
pub struct RunBlocks {
    blocks: BTreeMap<u64, RunBlock>,
    next: u64,
    /// The item open larger: its block's key and its id.
    pub larger: Option<(u64, u32)>,
    pub outbox: Vec<RunAction>,
    /// A newly waiting item was brought into view this frame
    /// ([`Self::take_revealed`]): where it is drawn.
    revealed: Option<egui::Id>,
    /// A step the person opened was scrolled into view since the last
    /// call ([`Self::take_brought`]): where it is drawn.
    brought: Option<egui::Id>,
}

impl RunBlocks {
    /// Add `block`; its key.
    pub fn add(&mut self, block: RunBlock) -> u64 {
        self.next += 1;
        self.blocks.insert(self.next, block);
        self.next
    }

    pub fn get(&self, key: u64) -> Option<&RunBlock> {
        self.blocks.get(&key)
    }

    pub fn get_mut(&mut self, key: u64) -> Option<&mut RunBlock> {
        self.blocks.get_mut(&key)
    }

    /// Answer a waiting decision item (`id` in block `key`) with `value`
    /// through the same `outbox` path as clicking Choose on the chat card.
    pub fn answer_decision(&mut self, key: u64, id: u32, value: &str) -> bool {
        let Some(block) = self.blocks.get_mut(&key) else {
            return false;
        };
        if !block.live {
            return false;
        }
        let Some(item) = block.items.get_mut(&id) else {
            return false;
        };
        if !item.decision || item.answered.is_some() || item.closed {
            return false;
        }
        item.state.answer.chosen = BTreeMap::from([("choice".to_owned(), vec![value.to_owned()])]);
        item.answered = Some("choose".into());
        block.waiting.remove(&id);
        if self.larger == Some((key, id)) {
            self.larger = None;
        }
        self.outbox.push(RunAction::Waited {
            key,
            waited: Waited::Did {
                id,
                action: "choose".into(),
                values: json!({"value": value}),
            },
        });
        true
    }

    /// New rows of block `key`'s run; an item the plugin places in the
    /// window opens there.
    pub fn apply(&mut self, key: u64, rows: &[StepRow]) {
        let Some(block) = self.blocks.get_mut(&key) else {
            return;
        };
        let before: BTreeSet<u32> = block.items.keys().copied().collect();
        for row in rows {
            block.apply(row);
        }
        let placed = block
            .items
            .values()
            .find(|i| !before.contains(&i.id) && i.place == PLACE_WINDOW)
            .map(|i| i.id);
        if let Some(id) = placed {
            self.larger = Some((key, id));
        }
    }

    /// Draw block `key` again from its folder alone, as every finished run
    /// is: what the person folded, opened and can undo stays.
    pub fn reread(&mut self, key: u64) -> Result<(), String> {
        let Some(block) = self.blocks.get(&key) else {
            return Ok(());
        };
        let Some(folder) = block.folder.clone() else {
            return Ok(());
        };
        let mut fresh = RunBlock::from_folder(&folder)?;
        fresh.folder = Some(folder);
        fresh.undo = block.undo;
        fresh.folded = block.folded;
        fresh.opened = block.opened.clone();
        if fresh.ended.is_none() {
            fresh.failed = block.failed.clone();
        }
        self.blocks.insert(key, fresh);
        Ok(())
    }

    /// Whether a step the person opened was scrolled into view since the
    /// last call: that scroll is not the person's.
    pub fn take_brought(&mut self) -> Option<egui::Id> {
        self.brought.take()
    }

    /// Whether a newly waiting item was brought into view since the last
    /// call: the chat then stops following its end.
    pub fn take_revealed(&mut self) -> Option<egui::Id> {
        self.revealed.take()
    }

    /// The title of the item open larger.
    pub fn larger_title(&self) -> Option<String> {
        let (key, id) = self.larger?;
        Some(self.blocks.get(&key)?.item_title(id))
    }

    /// Draw block `key` in the transcript.
    pub fn show_key(&mut self, ui: &mut egui::Ui, key: u64, engine: &Engine) {
        let larger = self.larger;
        let Some(block) = self.blocks.get_mut(&key) else {
            return;
        };
        let mut actions = Vec::new();
        let active = block.live;
        show_block(
            ui,
            Where { engine, key },
            block,
            &[],
            larger,
            active,
            &mut actions,
        );
        for action in actions {
            match action {
                Did::Run(action) => self.outbox.push(action),
                Did::Larger(id) => self.larger = Some((key, id)),
                Did::Back => self.larger = None,
                Did::Revealed(at) => self.revealed = Some(at),
                Did::Brought(at) => self.brought = Some(at),
            }
        }
    }

    /// Draw the item open larger, with its way back to the chat. Answers
    /// whether one is open.
    pub fn show_larger(&mut self, ui: &mut egui::Ui, engine: &Engine) -> bool {
        let Some((key, id)) = self.larger else {
            return false;
        };
        let Some(block) = self.blocks.get_mut(&key) else {
            self.larger = None;
            return false;
        };
        let mut actions = Vec::new();
        let title = block.item_title(id);
        let back = ui
            .horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let response = sparksmith_ui::ui_kit::button(
                        ui,
                        "Back to the chat",
                        sparksmith_ui::ui_kit::Button::Small,
                    );
                    let name = format!("Put {title} back in the chat");
                    response
                        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
                    response.clicked()
                })
                .inner
            })
            .inner;
        egui::ScrollArea::vertical()
            .id_salt(("run-item-larger", key, id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                draw_item(
                    ui,
                    Where { engine, key },
                    block,
                    id,
                    true,
                    true,
                    &mut actions,
                );
            });
        if back {
            self.larger = None;
        }
        for action in actions {
            match action {
                Did::Run(action) => self.outbox.push(action),
                Did::Larger(_) => {}
                Did::Back => self.larger = None,
                Did::Revealed(_) | Did::Brought(_) => {}
            }
        }
        true
    }
}

/// Which block is drawn, over which document.
#[derive(Clone, Copy)]
struct Where<'e> {
    engine: &'e Engine,
    key: u64,
}

/// What drawing a block did.
enum Did {
    Run(RunAction),
    Larger(u32),
    Back,
    /// A newly waiting item was scrolled to its top: the chat stops
    /// following its end. Where it is drawn ([`drawn`]).
    Revealed(egui::Id),
    /// A step the person opened was scrolled into view: the scroll is
    /// the chat's, not the person's. Where it is drawn ([`drawn`]).
    Brought(egui::Id),
}

/// A scroll the chat started towards something a block draws: where it is
/// drawn ([`drawn`]) and how it is aligned (`None`: the least scroll that
/// shows it). While it is under way the block asks for it again each
/// frame from where the thing is now, so egui's target follows it when
/// content above it changes ([`steer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steer {
    pub at: egui::Id,
    pub align: Option<egui::Align>,
}

fn steer_key() -> egui::Id {
    egui::Id::unique("run-blocks-steer")
}

/// The chat's scroll under way, if any, for the blocks to keep asking for.
pub fn steer(ctx: &egui::Context, steer: Option<Steer>) {
    ctx.data_mut(|d| d.insert_temp(steer_key(), steer));
}

/// Where the thing `at` names was drawn this pass; `None` when it was not
/// drawn this pass (folded, gone).
pub fn drawn(ctx: &egui::Context, at: egui::Id) -> Option<egui::Rect> {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| d.get_temp::<(egui::Rect, u64)>(at))
        .and_then(|(rect, drawn)| (drawn == pass).then_some(rect))
}

/// Keep where `rect` was drawn, under `ui`'s id, and ask for the chat's
/// scroll towards it again while one is under way.
fn mark(ui: &egui::Ui, rect: egui::Rect) -> egui::Id {
    let at = ui.scope_id().with("drawn");
    let pass = ui.ctx().cumulative_pass_nr();
    ui.ctx().data_mut(|d| d.insert_temp(at, (rect, pass)));
    if let Some(Some(steer)) = ui.ctx().data(|d| d.get_temp::<Option<Steer>>(steer_key()))
        && steer.at == at
    {
        ui.scroll_to_rect(aligned(rect, steer.align), steer.align);
    }
    at
}

/// The part of `rect` a scroll aligned so lines up: its top line for
/// `TOP`, all of it otherwise.
fn aligned(rect: egui::Rect, align: Option<egui::Align>) -> egui::Rect {
    match align {
        Some(egui::Align::TOP) => {
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 1.0))
        }
        _ => rect,
    }
}

/// What a step the person just opened (`opened`) shows comes into view,
/// with the least scroll that shows it.
fn bring(ui: &egui::Ui, opened: bool, drawn: egui::Rect, actions: &mut Vec<Did>) {
    let at = mark(ui, drawn);
    if opened {
        ui.scroll_to_rect(drawn, None);
        actions.push(Did::Brought(at));
    }
}

/// Draw `block` (the child at `path` of block `key`), its steps when open.
fn show_block(
    ui: &mut egui::Ui,
    at: Where<'_>,
    block: &mut RunBlock,
    path: &[usize],
    larger: Option<(u64, u32)>,
    active: bool,
    actions: &mut Vec<Did>,
) {
    let Where { engine, key } = at;
    let t = sparksmith_ui::theme::Tokens::get();
    let title = block.title.clone();
    let line = block.line();
    let level = match (&block.ended, &block.failed) {
        (Some(ending), _) if ending.outcome == Outcome::Partial => {
            Some(crate::kit::severity::Level::Warning)
        }
        (Some(ending), _) if ending.outcome == Outcome::Failed => {
            Some(crate::kit::severity::Level::Error)
        }
        (None, Some(_)) => Some(crate::kit::severity::Level::Error),
        _ => None,
    };
    let partial_note = block
        .ended
        .as_ref()
        .filter(|e| e.outcome == Outcome::Partial)
        .map(|e| e.summary.clone());
    let open = block.open();
    chat_cards::card(ui, &title, "", |ui| {
        ui.push_id(("run-block", key, path), |ui| {
            ui.horizontal(|ui| {
                let row_width = ui.available_width();
                let buttons = if block.live && path.is_empty() || block.undo {
                    110.0
                } else {
                    0.0
                };
                ui.allocate_ui(
                    egui::vec2((row_width - buttons).max(0.0), t.control_height),
                    |ui| {
                        if disclosure(ui, open, &line, &steps_word(block.steps.len()), level)
                            .clicked()
                        {
                            block.folded = Some(open);
                        }
                    },
                );
                if block.live && path.is_empty() {
                    let stop = sparksmith_ui::ui_kit::button(
                        ui,
                        "Stop",
                        sparksmith_ui::ui_kit::Button::Small,
                    );
                    let name = format!("Stop {title}");
                    stop.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
                    if stop.clicked() {
                        actions.push(Did::Run(RunAction::Stop { key }));
                    }
                } else if block.undo
                    && path.is_empty()
                    && sparksmith_ui::ui_kit::button(
                        ui,
                        "Undo run",
                        sparksmith_ui::ui_kit::Button::Small,
                    )
                    .clicked()
                {
                    actions.push(Did::Run(RunAction::UndoRun { key }));
                }
            });
            // Open or folded, the run says it is not tuned for the model.
            if let Some(warning) = &block.warning {
                chat_cards::note(ui, warning);
            }
            if !block.open() {
                if let Some(note) = &partial_note {
                    chat_cards::note(ui, &format!("Incomplete — {note}"));
                }
                return;
            }
            // The newest item that waits holds the keyboard.
            let focus = block
                .item_ids()
                .into_iter()
                .rev()
                .find(|id| block.waiting.contains(id));
            for index in 0..block.steps.len() {
                ui.push_id(("step", index), |ui| match &block.steps[index] {
                    Step::Item(id) => {
                        let id = *id;
                        if larger == Some((key, id)) && path.is_empty() {
                            let title = block.item_title(id);
                            // Wrapped, as every line of the column: a row
                            // that cannot wrap widens the column under it
                            // (and the dock cuts its other edge).
                            ui.horizontal_wrapped(|ui| {
                                chat_cards::note(ui, &format!("{title} is open larger"));
                                if sparksmith_ui::ui_kit::button(
                                    ui,
                                    "Back to the chat",
                                    sparksmith_ui::ui_kit::Button::Small,
                                )
                                .clicked()
                                {
                                    actions.push(Did::Back);
                                }
                            });
                        } else {
                            let holds = active && focus == Some(id);
                            let drawn = ui
                                .scope(|ui| {
                                    draw_item(
                                        ui,
                                        Where { engine, key },
                                        block,
                                        id,
                                        false,
                                        holds,
                                        actions,
                                    );
                                })
                                .response
                                .rect;
                            let at = mark(ui, drawn);
                            // A newly waiting item comes into view at its
                            // top, once: a tall one showed only its bottom
                            // while the chat followed its end.
                            if holds && block.revealed != Some(id) {
                                block.revealed = Some(id);
                                let top = Some(egui::Align::TOP);
                                ui.scroll_to_rect(aligned(drawn, top), top);
                                actions.push(Did::Revealed(at));
                            }
                        }
                    }
                    Step::Model {
                        prompt,
                        given,
                        answered,
                    } => {
                        let state = if answered.is_some() {
                            "answered"
                        } else {
                            "asked"
                        };
                        let shown = block.opened.contains(&index);
                        let clicked =
                            disclosure(ui, shown, &format!("Model: {prompt}"), state, None)
                                .clicked();
                        if clicked {
                            toggle(&mut block.opened, index);
                        }
                        if block.opened.contains(&index) {
                            let drawn = ui
                                .scope(|ui| {
                                    crate::kit::note(ui, "Given");
                                    detail(ui, &cut(given));
                                    if let Some(answered) = answered {
                                        crate::kit::note(ui, "Answered");
                                        detail(ui, &cut(answered));
                                    }
                                })
                                .response
                                .rect;
                            bring(ui, clicked, drawn, actions);
                        }
                    }
                    Step::Call {
                        entry,
                        params,
                        reply,
                    } => {
                        let waiting;
                        let (state, step_state) = match reply {
                            // The call waits for the window: what it is busy with.
                            None if block.window.is_some() => {
                                waiting = format!(
                                    "waiting for the window: {}",
                                    block.window.as_deref().unwrap_or_default()
                                );
                                (waiting.as_str(), Some(StepState::Check))
                            }
                            None => ("running", Some(StepState::Running)),
                            Some((_, true)) => ("done", Some(StepState::Done)),
                            Some((_, false)) => ("refused", Some(StepState::Check)),
                        };
                        let human = labels::command_label(entry, reply.is_none());
                        let shown = block.opened.contains(&index);
                        let clicked =
                            disclosure_step(ui, shown, &human, state, step_state).clicked();
                        if clicked {
                            toggle(&mut block.opened, index);
                        }
                        if block.opened.contains(&index) {
                            let drawn = ui
                                .scope(|ui| {
                                    let mut details_open = true;
                                    let details_id =
                                        ui.make_persistent_id(("run-call-details", index));
                                    let _ = ui_kit::disclosure_header(
                                        ui,
                                        details_id,
                                        "Details",
                                        &mut details_open,
                                    );
                                    if details_open {
                                        crate::kit::note(ui, &format!("Command: {entry}"));
                                        if !params.is_empty() {
                                            crate::kit::note(ui, "Input");
                                            detail(ui, &cut(params));
                                        }
                                        if let Some((reply, _)) = reply {
                                            crate::kit::note(ui, "Reply");
                                            detail(ui, &cut(reply));
                                        }
                                    }
                                })
                                .response
                                .rect;
                            bring(ui, clicked, drawn, actions);
                        }
                    }
                    Step::Child(child) => {
                        let child = *child;
                        let mut inner = path.to_vec();
                        inner.push(child);
                        if let Some(block) = block.children.get_mut(child) {
                            show_block(
                                ui,
                                Where { engine, key },
                                block,
                                &inner,
                                None,
                                false,
                                actions,
                            );
                        }
                    }
                    Step::Note(text) => {
                        chat_cards::note(ui, text);
                    }
                });
            }
        });
    });
}

/// "1 step", "6 steps".
fn steps_word(n: usize) -> String {
    if n == 1 {
        "1 step".into()
    } else {
        format!("{n} steps")
    }
}

fn toggle(set: &mut BTreeSet<usize>, index: usize) {
    if !set.remove(&index) {
        set.insert(index);
    }
}

/// Draw item `id` of `block`; `large`: in the pane, with the layout's
/// `large` arrangement.
fn draw_item(
    ui: &mut egui::Ui,
    at: Where<'_>,
    block: &mut RunBlock,
    id: u32,
    large: bool,
    active: bool,
    actions: &mut Vec<Did>,
) {
    let Where { engine, key } = at;
    let closed = match block.items.get(&id) {
        Some(item) => block.closed(item),
        None => return,
    };
    let layout = match block.items.get(&id).map(|item| block.layout(item)) {
        Some(Ok(layout)) => layout,
        Some(Err(why)) => {
            chat_cards::note(ui, &why);
            return;
        }
        None => return,
    };
    let title = block.item_title(id);
    let ledger = block.ledger.clone();
    let Some(item) = block.items.get_mut(&id) else {
        return;
    };
    let waits = match item.waits {
        Waits::No => items::Waits::No,
        Waits::Once => items::Waits::Once,
        Waits::Open => items::Waits::Open,
    };
    let is_publish =
        item.decision && item.decision_kind == crate::app::part_publish_modal::KIND_PUBLISH;
    let event = if item.decision {
        draw_decision_card(
            ui,
            key,
            id,
            &title,
            item,
            closed.as_deref(),
            large,
            active,
            is_publish,
            actions,
        )
    } else {
        let shown = items::Item {
            id: egui::Id::unique(("run-item", key, id)),
            layout: &layout,
            data: &item.data,
            waits,
            closed: closed.as_deref(),
            large,
            active,
        };
        let host = crate::items_host::AppItemsHost {
            engine,
            ledger: &ledger,
            pages: Some(&block.pages),
        };
        let inner = ui.scope(|ui| items::show(ui, &shown, &host, &mut item.state));
        if !large && closed.is_none() {
            let t = Tokens::get();
            let card_rect = inner.response.rect;
            let side = (t.control_height - 4.0).clamp(18.0, 22.0);
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(
                    (card_rect.right() - t.space_8 - side).max(card_rect.left()),
                    card_rect.top() + t.space_6,
                ),
                egui::vec2(side, side),
            );
            let resp = expand_icon_button_at(
                ui,
                egui::Id::unique(("run-item-expand", key, id)),
                icon_rect,
                &title,
            );
            if resp.clicked() {
                actions.push(Did::Larger(id));
            }
        }
        inner.inner
    };
    let Some(event) = event else {
        return;
    };
    let waited = match event {
        ItemEvent::Answer { action: _, values } if item.decision => {
            let value = values
                .chosen
                .get("choice")
                .and_then(|c| c.first())
                .cloned()
                .unwrap_or_default();
            Waited::Did {
                id,
                action: "choose".into(),
                values: json!({"value": value}),
            }
        }
        ItemEvent::Answer { action, values } | ItemEvent::Input { action, values } => Waited::Did {
            id,
            action,
            values: serde_json::to_value(values).unwrap_or(Value::Null),
        },
        ItemEvent::Stop => {
            actions.push(Did::Run(RunAction::Stop { key }));
            return;
        }
        ItemEvent::Reopen(decision) => Waited::Did {
            id,
            action: "reopen".into(),
            values: json!({"decision": decision}),
        },
    };
    // Answered once: read-only from now, before the run says so.
    if item.waits == Waits::Once
        && let Waited::Did { action, .. } = &waited
    {
        item.answered = Some(action.clone());
    }
    if large && item.waits == Waits::Once {
        actions.push(Did::Back);
    }
    actions.push(Did::Run(RunAction::Waited { key, waited }));
}

/// Human-readable summary of the chosen option for an answered decision item,
/// replacing raw `"Answered: choose"` with the chosen candidate's title or value.
fn human_answer_summary(item: &Shown, action: &str) -> Option<String> {
    if !item.decision {
        return None;
    }
    let chosen_val = item
        .state
        .answer
        .chosen
        .get("choice")
        .and_then(|c| c.first())
        .map(String::as_str)?;
    let chosen_title = item.data["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| sparksmith_items::shown(&c["value"]) == chosen_val)
        .map(|c| sparksmith_items::shown(&c["title"]))
        .filter(|t| !t.is_empty());
    let text = chosen_title.unwrap_or_else(|| chosen_val.to_owned());
    if text.is_empty() {
        return Some(format_action_word(action));
    }
    Some(text)
}

fn format_action_word(action: &str) -> String {
    match action.trim() {
        "choose" => "Chosen".to_owned(),
        "accept" => "Accepted".to_owned(),
        "submit" => "Submitted".to_owned(),
        "confirm" => "Confirmed".to_owned(),
        "skip" => "Skipped".to_owned(),
        "reopen" => "Reopened".to_owned(),
        "" => "Answered".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Answered".to_owned(),
            }
        }
    }
}

/// Compact expand icon button allocated inline in a card header (`"Open {title} larger"`).
fn expand_icon_button(ui: &mut egui::Ui, id: egui::Id, title: &str) -> egui::Response {
    let t = Tokens::get();
    let side = (t.control_height - 4.0).clamp(18.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    expand_icon_button_at(ui, id, rect, title)
}

/// Compact expand icon button painted at `rect` inside an existing card header.
fn expand_icon_button_at(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    title: &str,
) -> egui::Response {
    let t = Tokens::get();
    let response = ui.interact(rect, id, egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let opacity = if response.hovered() || response.has_focus() {
        1.0
    } else {
        0.75
    };
    sparksmith_ui::icons::paint_on(ui.painter(), rect.shrink(3.0), "fit", None, opacity);
    let accessible = format!("Open {title} larger");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Open larger")
}

/// Whether one evidence object represents a structured review warning that must
/// be promoted into the high-contrast warning callout.
///
/// Locked `part.publish` contract:
/// - `keep` candidate's `evidence` contains **warnings ONLY** (empty when clean).
/// - `publish` candidate's `evidence` contains `component.check` summary and
///   `library.review_check` accepted (**never** warnings).
///
/// On other decision kinds, explicit `severity` (`warning`/`warn`/`error`/`caution`),
/// non-`"accepted"` `library.review_check`, or `check`/`rule` evidence when
/// `recommended == "keep"` are treated as warnings.
fn is_warning_evidence(
    decision_kind: &str,
    candidate_value: &str,
    recommended: &str,
    ev: &Value,
) -> bool {
    let is_publish = decision_kind == crate::app::part_publish_modal::KIND_PUBLISH;
    if is_publish {
        // Locked contract: on `part.publish`, warnings live EXCLUSIVELY on `keep`.
        if candidate_value != "keep" {
            return false;
        }
        let reference = ev["reference"].as_str().unwrap_or_default().trim();
        let location = ev["location"].as_str().unwrap_or_default().trim();
        let quote = ev["quote"].as_str().unwrap_or_default().trim();
        return !reference.is_empty() || !location.is_empty() || !quote.is_empty();
    }
    let page = ev["page"].as_u64().unwrap_or(0);
    let severity = ev["severity"].as_str().unwrap_or_default();
    if matches!(
        severity.to_ascii_lowercase().as_str(),
        "warning" | "warn" | "error" | "caution"
    ) {
        return true;
    }
    if page > 0 {
        return false;
    }
    let source = ev["source"].as_str().unwrap_or_default().trim();
    let reference = ev["reference"].as_str().unwrap_or_default().trim();
    let quote = ev["quote"].as_str().unwrap_or_default().trim();
    if reference == "library.review_check" && quote.eq_ignore_ascii_case("accepted") {
        return false;
    }
    if reference == "library.review_check" && !quote.is_empty() {
        return true;
    }
    let is_check_or_rule =
        source.eq_ignore_ascii_case("check") || source.eq_ignore_ascii_case("rule");
    recommended == "keep" && is_check_or_rule && (!reference.is_empty() || !quote.is_empty())
}

/// Format one structured warning evidence object as `{reference} · {location} — {quote}`,
/// omitting only empty fields and NEVER dropping `reference` (e.g. `footprint.mask_web`,
/// `pin.electrical_conflict`).
pub(crate) fn format_warning_evidence(ev: &Value) -> String {
    let reference = ev["reference"].as_str().unwrap_or_default().trim();
    let location = ev["location"].as_str().unwrap_or_default().trim();
    let quote = ev["quote"].as_str().unwrap_or_default().trim();
    let head = match (reference.is_empty(), location.is_empty()) {
        (false, false) => format!("{reference} \u{00b7} {location}"),
        (false, true) => reference.to_owned(),
        (true, false) => location.to_owned(),
        (true, true) => String::new(),
    };
    match (head.is_empty(), quote.is_empty()) {
        (false, false) => format!("{head} \u{2014} {quote}"),
        (false, true) => head,
        (true, false) => quote.to_owned(),
        (true, true) => sparksmith_items::evidence_line(ev),
    }
}

/// Extract all unresolved review warning lines from a decision's payload (`data`),
/// its `decision_kind`, and its `recommended` choice.
///
/// On `part.publish`, warnings come exclusively from the `keep` candidate's
/// `evidence`; when `keep.evidence` is empty, `has_warnings` is `false` so clean
/// publishes show no warning callout box.
pub(crate) fn extract_decision_warnings(
    decision_kind: &str,
    data: &Value,
    recommended: &str,
) -> DecisionWarnings {
    let is_publish = decision_kind == crate::app::part_publish_modal::KIND_PUBLISH;
    let recommended_keep = recommended == "keep";
    let mut lines: Vec<String> = Vec::new();
    let mut push_unique = |line: String| {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !lines.iter().any(|existing| existing == trimmed) {
            lines.push(trimmed.to_owned());
        }
    };

    if !is_publish {
        if let Some(summary) = data["summary"].as_str().map(str::trim)
            && !summary.is_empty()
            && recommended_keep
        {
            push_unique(summary.to_owned());
        }
        for entry in data["warnings"].as_array().into_iter().flatten() {
            if let Some(text) = entry.as_str() {
                push_unique(text.to_owned());
            } else {
                push_unique(format_warning_evidence(entry));
            }
        }
        for ev in data["evidence"].as_array().into_iter().flatten() {
            if is_warning_evidence(decision_kind, "", recommended, ev) {
                push_unique(format_warning_evidence(ev));
            }
        }
    }
    for option in data["candidates"].as_array().into_iter().flatten() {
        let candidate_value = sparksmith_items::shown(&option["value"]);
        for ev in option["evidence"].as_array().into_iter().flatten() {
            if is_warning_evidence(decision_kind, &candidate_value, recommended, ev) {
                push_unique(format_warning_evidence(ev));
            }
        }
    }

    let has_warnings = if is_publish {
        !lines.is_empty()
    } else {
        recommended_keep || !lines.is_empty()
    };
    if !is_publish && has_warnings && lines.is_empty() {
        lines.push(
            "Unresolved review warnings exist — keeping drafts for review is recommended before publishing."
                .to_owned(),
        );
    }
    DecisionWarnings {
        has_warnings,
        lines,
    }
}

/// Render a plugin decision card on [`chat_cards::card_frame`] with:
/// - Compact expand icon in the card header (no `"Larger"` button underneath),
/// - High-contrast WCAG-AA warning callout when unresolved warnings exist,
/// - Explicit `Recommended` badge and caution styling on `publish` under warnings,
/// - Clearly visible datasheet page citations (`p. 4` verified badge + quote),
/// - Concise human publish summary with full revision breakdown tucked inside `Details`.
#[allow(clippy::too_many_arguments)]
fn draw_decision_card(
    ui: &mut egui::Ui,
    key: u64,
    id: u32,
    title: &str,
    item: &mut Shown,
    closed: Option<&str>,
    large: bool,
    active: bool,
    is_publish: bool,
    actions: &mut Vec<Did>,
) -> Option<ItemEvent> {
    let t = Tokens::get();
    let live = closed.is_none() && item.waits != Waits::No;
    let card_id = egui::Id::unique(("run-decision", key, id));
    let held = ui.memory(|m| m.focused().is_some());
    let warnings = extract_decision_warnings(&item.decision_kind, &item.data, &item.recommended);
    let mut event = None;

    let _ = chat_cards::card_frame(ui, CardVariant::Decision, |ui| {
        ui.push_id(card_id, |ui| {
            ui.spacing_mut().item_spacing.y = t.space_6;

            // Header row: question title + compact expand icon button on the right.
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.x = t.space_6;
                if !large && closed.is_none() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if expand_icon_button(ui, card_id.with("expand"), title).clicked() {
                            actions.push(Did::Larger(id));
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(title)
                                        .font(type_face::semibold(t.font_button))
                                        .color(t.form_ink),
                                )
                                .wrap(),
                            );
                        });
                    });
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(title)
                                .font(type_face::semibold(t.font_button))
                                .color(t.form_ink),
                        )
                        .wrap(),
                    );
                }
            });

            if let Some(why) = closed {
                chat_cards::note(ui, why);
            }

            // High-contrast warning callout box whenever unresolved warnings exist.
            if warnings.has_warnings {
                let heading = if is_publish {
                    "Unresolved review warnings"
                } else {
                    "Review warnings"
                };
                chat_cards::warning_callout(ui, heading, &warnings.lines);
            }

            let chosen = item
                .state
                .answer
                .chosen
                .get("choice")
                .and_then(|c| c.first())
                .cloned();
            let mut picked = None;
            let mut detail_lines: Vec<String> = Vec::new();

            ui.add_enabled_ui(live, |ui| {
                for (opt_idx, option) in item.data["candidates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(sparksmith_items::MAX_ROWS)
                    .enumerate()
                {
                    let value = sparksmith_items::shown(&option["value"]);
                    let opt_title = sparksmith_items::shown(&option["title"]);
                    let selected = chosen.as_deref() == Some(value.as_str());
                    let is_recommended = !item.recommended.is_empty() && value == item.recommended;
                    let is_caution_option = warnings.has_warnings && value == "publish";
                    let row_tone = if selected && is_caution_option {
                        CardRowTone::Warning
                    } else if selected {
                        CardRowTone::Accent
                    } else {
                        CardRowTone::Neutral
                    };
                    let inner = chat_cards::card_row(ui, row_tone, |ui| {
                        ui.spacing_mut().item_spacing.y = t.space_4;
                        let resp = ui
                            .horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(t.space_6, t.space_4);
                                let resp = ui.add_enabled(
                                    live,
                                    egui::Button::selectable(
                                        selected,
                                        egui::RichText::new(&opt_title)
                                            .font(type_face::semibold(t.font_label)),
                                    ),
                                );
                                resp.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::Role::RadioButton,
                                        live,
                                        selected,
                                        &opt_title,
                                    )
                                });
                                if is_recommended {
                                    let _ = chat_cards::chip(ui, "Recommended", ChipTone::Accent);
                                } else if is_caution_option {
                                    let _ = chat_cards::chip(
                                        ui,
                                        "Publishes with warnings",
                                        ChipTone::Warning,
                                    );
                                }
                                resp
                            })
                            .inner;

                        // Render non-warning evidence lines:
                        // - Warning evidence lines were promoted into the high-contrast callout above.
                        // - Datasheet page citations (`page > 0`) ALWAYS stay clearly visible
                        //   with a verified page badge (never hidden inside `Details`!).
                        // - Verbose check / revision strings collapse cleanly into human summary +
                        //   `Details` disclosure.
                        for ev in option["evidence"].as_array().into_iter().flatten() {
                            if is_warning_evidence(
                                &item.decision_kind,
                                &value,
                                &item.recommended,
                                ev,
                            ) {
                                continue;
                            }
                            let page = ev["page"].as_u64().unwrap_or(0);
                            let reference = ev["reference"].as_str().unwrap_or_default();
                            let quote = ev["quote"].as_str().unwrap_or_default();
                            let location = ev["location"].as_str().unwrap_or_default();

                            if page > 0 {
                                // Datasheet page citation: always visible with page badge!
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing =
                                        egui::vec2(t.space_4, t.space_2);
                                    let _ = chat_cards::chip(
                                        ui,
                                        &format!("p. {page}"),
                                        ChipTone::Accent,
                                    );
                                    let mut provenance = String::new();
                                    if !reference.is_empty() {
                                        provenance.push_str(reference);
                                    } else if !location.is_empty() {
                                        provenance.push_str(location);
                                    }
                                    if !quote.is_empty() {
                                        if !provenance.is_empty() {
                                            provenance.push_str(" · ");
                                        }
                                        provenance.push_str(&format!("\u{201c}{quote}\u{201d}"));
                                    }
                                    if !provenance.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(provenance)
                                                    .size(t.font_small)
                                                    .color(t.form_dim),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                            } else if let Some((concise, rev_details)) =
                                labels::summarize_publish_note(quote)
                            {
                                // Concise publish summary on the card (skip if option title already
                                // states it verbatim), full revision list in `Details`.
                                if opt_title != concise {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&concise)
                                                .size(t.font_small)
                                                .color(t.form_dim),
                                        )
                                        .wrap(),
                                    );
                                }
                                let entry = format!("Revisions ({reference}): {rev_details}");
                                if !detail_lines.contains(&entry) {
                                    detail_lines.push(entry);
                                }
                            } else if reference == "library.review_check" && quote == "accepted" {
                                if !warnings.has_warnings {
                                    ui.horizontal_wrapped(|ui| {
                                        let _ = chat_cards::chip(
                                            ui,
                                            "Review accepted",
                                            ChipTone::Success,
                                        );
                                    });
                                }
                                let entry = format!("{reference}: {quote}");
                                if !detail_lines.contains(&entry) {
                                    detail_lines.push(entry);
                                }
                            } else {
                                let cite = sparksmith_items::evidence_line(ev);
                                let text = if quote.is_empty() {
                                    cite
                                } else if cite.is_empty() {
                                    format!("\u{201c}{quote}\u{201d}")
                                } else {
                                    format!("{cite}: \u{201c}{quote}\u{201d}")
                                };
                                if !text.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(text)
                                                .size(t.font_small)
                                                .color(t.form_dim),
                                        )
                                        .wrap(),
                                    );
                                }
                            }
                        }
                        let _ = opt_idx;
                        resp
                    });
                    if inner.inner.clicked() && !selected {
                        picked = Some(value);
                    }
                }
            });

            if let Some(value) = picked {
                item.state
                    .answer
                    .chosen
                    .insert("choice".to_owned(), vec![value]);
            }

            if !detail_lines.is_empty() {
                let details_id = card_id.with("details");
                let mut open = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(details_id))
                    .unwrap_or(false);
                if ui_kit::disclosure_header(ui, details_id, "Details", &mut open).changed() {
                    ui.ctx().data_mut(|d| d.insert_temp(details_id, open));
                }
                if open {
                    detail(ui, &detail_lines.join("\n"));
                }
            }

            if live {
                let active_choice = item
                    .state
                    .answer
                    .chosen
                    .get("choice")
                    .and_then(|c| c.first())
                    .map(String::as_str);
                let chosen_is_caution = warnings.has_warnings && active_choice == Some("publish");
                let mut buttons = Vec::new();
                if is_publish {
                    buttons.push(FooterButton::new("Review & Publish…"));
                }
                let choose_idx = buttons.len();
                if chosen_is_caution {
                    buttons.push(FooterButton::caution("Choose"));
                } else {
                    buttons.push(FooterButton::primary("Choose"));
                }
                let clicked = chat_cards::footer(ui, &buttons);
                let entered =
                    !held && matches!(chat_cards::card_key(ui, active), Some(CardKey::Accept));
                if is_publish && clicked == Some(0) {
                    actions.push(Did::Run(RunAction::ReviewPublish { key, id }));
                } else if clicked == Some(choose_idx) || entered {
                    event = Some(ItemEvent::Answer {
                        action: "choose".to_owned(),
                        values: item.state.answer.clone(),
                    });
                }
            }
        });
    });

    event
}

/// `row` with the id of each request and of its event moved by `offset`:
/// a child run's row, as its parent's block keeps it.
fn shifted(row: &StepRow, offset: u32) -> Option<StepRow> {
    let mut value = serde_json::to_value(row).ok()?;
    let shift = |tagged: &mut Value| {
        if let Some(inner) = tagged.as_object_mut().and_then(|o| o.values_mut().next())
            && let Some(id) = inner.get_mut("id")
            && let Some(n) = id.as_u64()
        {
            *id = json!(n.saturating_add(u64::from(offset)));
        }
    };
    if let Some(event) = value.get_mut("event") {
        shift(event);
    }
    if let Some(requests) = value.get_mut("requests").and_then(Value::as_array_mut) {
        for request in requests {
            shift(request);
        }
    }
    serde_json::from_value(value).ok()
}
#[cfg(test)]
#[path = "run_blocks_tests.rs"]
mod tests;
