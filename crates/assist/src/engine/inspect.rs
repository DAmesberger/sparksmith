//! The run inspector (`docs/decision-engine.md`, "Inspecting a run"): a
//! run's folder read into one timeline, from its record
//! ([`super::RECORD_FILE`]: the arm, the step rows, a model row per model
//! request, the end row) and its kept run ([`super::RUN_FILE`]: the ledger,
//! what was open, the content behind handles), with a bench case's score
//! ([`super::bench::SCORE_FILE`]) when there is one.
//!
//! Every row is read as plain JSON and only the fields named here are
//! taken, so a record written by an older build reads too: what it lacks
//! (the end row, the model rows' conversations) is said in `notes`, and
//! how such a run ended is inferred from what it left, marked so.
//!
//! **Bounded.** The record is read a line at a time; a line longer than
//! [`RECORD_LINE_BYTES`] is skipped and named. A step keeps short excerpts
//! only, at most [`KEPT_STEPS`] steps are kept (the rest are counted), and
//! the whole text of one step is kept only when it is asked for. A kept run
//! larger than [`RUN_FILE_BYTES`] is not read. Text that looks like a
//! secret (an API key, a bearer token) is never shown.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// The longest record line read.
pub const RECORD_LINE_BYTES: usize = 32 * 1024 * 1024;
/// The largest kept run read.
pub const RUN_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// The largest score or meta file read.
const SMALL_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Most steps kept in a timeline; the rest are counted.
pub const KEPT_STEPS: usize = 100_000;
/// Characters of an excerpt.
pub const EXCERPT_CHARS: usize = 240;
/// Characters of a message (a refusal, a note) kept whole up to this.
pub const MESSAGE_CHARS: usize = 1200;
/// Characters of a handle's content shown with a step's whole text.
pub const CONTENT_CHARS: usize = 64 * 1024;
/// The inspection's format.
pub const FORMAT: u32 = 1;

/// Tokens of model requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub reasoning: u64,
}

impl Tokens {
    pub fn add(&mut self, other: Tokens) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
}

/// What ran: the plugin, its harness and module by hash, the model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arm {
    pub plugin: String,
    pub version: String,
    pub harness: String,
    pub harness_digest: String,
    pub module_sha256: String,
    pub model: String,
    /// The connection's declared capabilities, as the run's facts say them.
    pub capabilities: String,
    /// What the run's start told the plugin of the host.
    pub vision: Option<bool>,
    pub window: Option<bool>,
}

/// A bench case's score, as the bench kept it beside the run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseFacts {
    pub case: String,
    pub split: String,
    pub ended: String,
    pub right: bool,
    /// Truths no decision answered.
    pub missing: Vec<String>,
    /// Why the host ended the run, as the score keeps it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// Where a problem was seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A sample of a model request that gave no fitting answer.
    #[default]
    ModelRefusal,
    /// A call or data read the host refused.
    CallRefusal,
    /// A verifier that did not pass a recorded answer.
    Verifier,
    /// A call the model made inside a model request that was refused or
    /// never ran (records with conversations only).
    TurnRefusal,
    /// A model request's value the plugin fills with what went wrong
    /// before (which values do is the plugin's: its fault rules name them).
    Note,
    /// The run's end: the host's reason, or the plugin's summary of a run
    /// that did not end made.
    End,
    /// A fact of the record's own shape (`code` names it): a decision
    /// answered again with another value, a request cut off at the output
    /// limit, a conversation that stopped calling tools.
    Fact,
}

impl Source {
    pub fn word(self) -> &'static str {
        match self {
            Self::ModelRefusal => "model_refusal",
            Self::CallRefusal => "call_refusal",
            Self::Verifier => "verifier",
            Self::TurnRefusal => "turn_refusal",
            Self::Note => "note",
            Self::End => "end",
            Self::Fact => "fact",
        }
    }
}

/// One problem a step shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub source: Source,
    /// The refusal's code, the fact's name; empty where there is none.
    pub code: String,
    /// The verifier, the value's name, the tool called.
    pub by: String,
    /// The decision it is about, when one is named.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision: String,
    pub message: String,
}

/// One request of a model conversation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sent {
    pub stop_reason: String,
    pub tokens: Tokens,
    pub seconds: f64,
    pub tools: Vec<String>,
}

/// One sample's conversation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnView {
    pub requests: Vec<Sent>,
    pub condensed: u32,
    pub stop: String,
}

/// A model request: what was asked and what it answered.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCall {
    pub id: u32,
    pub prompt: String,
    pub schema: String,
    pub samples: u32,
    /// The step that asked it.
    pub asked_at: u64,
    /// This prompt's how-manieth request in the run, from 1.
    pub ask: u32,
    /// What the placeholders took, by name, each as an excerpt.
    pub values: BTreeMap<String, String>,
    /// Bytes of the values and of each piece of context, as JSON.
    pub values_bytes: u64,
    pub context: Vec<String>,
    /// Characters sent beside the system text, as the record kept them (0
    /// in older records).
    pub sent_chars: u64,
    /// Requests sent to the model for it (a refused answer's second try
    /// and a tool round each count).
    pub requests: u32,
    pub tokens: Tokens,
    pub ms: f64,
    pub cached: bool,
    pub answers: u32,
    pub refused: u32,
    /// Each sample's conversation (empty in older records).
    pub turns: Vec<TurnView>,
}

/// A decision as a step recorded it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub by: String,
    pub value: String,
    /// Verifiers that passed and that did not.
    pub passed: u32,
    pub refused: u32,
}

/// Something the person was shown, and what they did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub id: u32,
    /// `decision` or `item`.
    pub card: String,
    /// The decision's id, or the item's layout (and the decision its data
    /// names).
    pub what: String,
    pub shown_at: u64,
    pub recommended: String,
    pub waits: String,
    /// The step the answer was delivered at, the action and the values.
    pub answered_at: Option<u64>,
    pub action: String,
    pub values: String,
}

/// One step of the timeline.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StepView {
    pub n: u64,
    /// The model prompt the run was at: the one this step asks or answers,
    /// else the last one asked; `start` before any.
    pub stage: String,
    /// The event's kind and the request it answers.
    pub event: String,
    pub answers: Option<u32>,
    /// The event in one line.
    pub got: String,
    /// The step's requests, one line each.
    pub requests: Vec<String>,
    /// The model request this step's event answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelCall>,
    /// The decisions it recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recorded: Vec<Recorded>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<Problem>,
    pub ms: f64,
    pub fuel: u64,
    pub state_bytes: u64,
}

/// Where a stage's work went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StageSummary {
    pub stage: String,
    pub steps: u64,
    /// Model requests the plugin made, and the requests sent for them.
    pub asks: u32,
    pub requests: u32,
    /// Samples that gave no fitting answer.
    pub refused: u32,
    /// Asks of this prompt beyond the first.
    pub retries: u32,
    pub calls: u32,
    pub call_refusals: u32,
    pub verifier_refusals: u32,
    pub tokens: Tokens,
    pub model_ms: f64,
}

/// The run as a whole.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// `made`, `partial`, `cancelled`, `failed`, `waiting`, or `unknown`.
    pub outcome: String,
    /// `plugin`, `host`, `person` (Stop), `waiting`, or `unknown`.
    pub ended_by: String,
    /// The plugin's summary or the host's reason.
    pub why: String,
    /// `why` is worked out from what the run left, not recorded.
    pub inferred: bool,
    pub steps: u64,
    pub asks: u32,
    pub requests: u32,
    pub refused: u32,
    pub call_refusals: u32,
    pub verifier_refusals: u32,
    pub condensed: u32,
    /// Spent: the model requests that were sent.
    pub tokens: Tokens,
    /// Answers the model-answer cache gave: what they first cost.
    pub reused: Tokens,
    pub model_ms: f64,
    pub step_ms: f64,
    /// Wall time, when the record or the score says it.
    pub seconds: Option<f64>,
    /// What was open when the record ends: `id kind`.
    pub open_at_end: Vec<String>,
    /// The decisions as the run left them, by status.
    pub decisions: BTreeMap<String, u32>,
    pub warnings: Vec<String>,
}

/// The whole text of one step: every field of its row, the model row it
/// joins, and the content of the handles it names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StepDetail {
    pub n: u64,
    pub row: Value,
    pub model_row: Option<Value>,
    /// Handle → its content as text (cut to [`CONTENT_CHARS`]).
    pub content: BTreeMap<String, String>,
}

/// A run's folder, inspected.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Inspection {
    pub format: u32,
    /// The folder's last component: its name among others.
    pub name: String,
    pub arm: Arm,
    /// What the run worked on: the bench case, else the run's first text
    /// input (or the input a plugin's fault rules name).
    pub subject: String,
    pub case: Option<CaseFacts>,
    pub summary: Summary,
    pub stages: Vec<StageSummary>,
    pub cards: Vec<Card>,
    pub steps: Vec<StepView>,
    /// Steps not kept in `steps` ([`KEPT_STEPS`]).
    pub steps_dropped: u64,
    /// The ledger as the run left it.
    pub decisions: Vec<Recorded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<StepDetail>,
    /// What could not be read, and what the record lacks.
    pub notes: Vec<String>,
}

/// What to inspect beyond the timeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Keep the whole text of this step.
    pub step: Option<u64>,
    /// The run input that names what the run worked on.
    pub subject_input: Option<String>,
}

// ---------------------------------------------------------------------------
// Text

/// `text` with anything that looks like a secret replaced: an API key
/// (`sk-…`, `AKIA…`), a bearer token, a `key=`/`token=` value.
pub fn redact(text: &str) -> String {
    const MARKS: [(&str, usize); 6] = [
        ("sk-", 16),
        ("AKIA", 12),
        ("Bearer ", 12),
        ("api_key=", 8),
        ("apikey=", 8),
        ("token=", 12),
    ];
    let secretish = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for (mark, least) in MARKS {
            if let Some(after) = rest.strip_prefix(mark) {
                let run: usize = after
                    .chars()
                    .take_while(|c| secretish(*c))
                    .map(char::len_utf8)
                    .sum();
                if run >= least {
                    out.push_str(mark);
                    out.push_str("[redacted]");
                    rest = &after[run..];
                    continue 'scan;
                }
            }
        }
        let mut chars = rest.chars();
        if let Some(c) = chars.next() {
            out.push(c);
        }
        rest = chars.as_str();
    }
    out
}

/// `text` on one line, redacted, cut to `chars`.
pub fn excerpt(text: &str, chars: usize) -> String {
    let one: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    super::drive::cut_text(&redact(one.trim()), chars)
}

/// A JSON value as text: a string as itself, anything else as JSON.
fn as_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A count of bytes in a few characters.
pub fn bytes_word(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

// ---------------------------------------------------------------------------
// Reading

/// The lines of `reader`, each at most `max` bytes: a longer one is skipped
/// whole and reported as `Err(line number)`.
pub struct BoundedLines<R> {
    reader: R,
    max: usize,
    line: usize,
}

impl<R: BufRead> BoundedLines<R> {
    pub fn new(reader: R, max: usize) -> Self {
        Self {
            reader,
            max,
            line: 0,
        }
    }
}

/// A line of a bounded reader.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Text(usize, String),
    /// Longer than the bound; skipped.
    TooLong(usize),
    /// Not UTF-8, or the file could not be read on.
    Broken(usize, String),
}

impl<R: BufRead> Iterator for BoundedLines<R> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        let mut buf = Vec::new();
        let mut too_long = false;
        loop {
            let (done, used) = match self.reader.fill_buf() {
                Ok([]) => {
                    if buf.is_empty() && !too_long {
                        return None;
                    }
                    (true, 0)
                }
                Ok(available) => match available.iter().position(|b| *b == b'\n') {
                    Some(at) => {
                        if !too_long && buf.len() + at <= self.max {
                            buf.extend_from_slice(&available[..at]);
                        } else {
                            too_long = true;
                        }
                        (true, at + 1)
                    }
                    None => {
                        if !too_long && buf.len() + available.len() <= self.max {
                            buf.extend_from_slice(available);
                        } else {
                            too_long = true;
                            buf = Vec::new();
                        }
                        (false, available.len())
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.line += 1;
                    let line = self.line;
                    // Nothing more can be read.
                    self.max = 0;
                    let _ = std::io::copy(&mut self.reader, &mut std::io::sink());
                    return Some(Line::Broken(line, e.to_string()));
                }
            };
            self.reader.consume(used);
            if done {
                break;
            }
        }
        self.line += 1;
        if too_long {
            return Some(Line::TooLong(self.line));
        }
        Some(match String::from_utf8(buf) {
            Ok(text) => Line::Text(self.line, text),
            Err(_) => Line::Broken(self.line, "not UTF-8".into()),
        })
    }
}

/// A small JSON file, when it is there and no larger than `max`.
fn small_json(path: &Path, max: u64, notes: &mut Vec<String>) -> Option<Value> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > max {
        notes.push(format!(
            "{name} is {}, more than the {} read; it was left out.",
            bytes_word(meta.len()),
            bytes_word(max)
        ));
        return None;
    }
    let text = std::fs::read(path).ok()?;
    match serde_json::from_slice(&text) {
        Ok(value) => Some(value),
        Err(e) => {
            notes.push(format!("{name} does not read as JSON: {e}"));
            None
        }
    }
}

/// What the inspector takes of a kept run.
#[derive(Deserialize, Default)]
struct Kept {
    #[serde(default)]
    on: Option<Value>,
    #[serde(default)]
    run: Option<KeptRun>,
}

#[derive(Deserialize, Default)]
struct KeptRun {
    #[serde(default)]
    ended: Option<Value>,
    #[serde(default)]
    open: BTreeMap<String, Value>,
    #[serde(default)]
    ledger: Option<Value>,
    #[serde(default)]
    steps: u64,
    #[serde(default)]
    met: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize, Default)]
struct KeptBlobs {
    #[serde(default)]
    run: Option<KeptBlobsRun>,
}

#[derive(Deserialize, Default)]
struct KeptBlobsRun {
    #[serde(default)]
    blobs: Option<HeldBlobs>,
}

#[derive(Deserialize, Default)]
struct HeldBlobs {
    #[serde(default)]
    held: BTreeMap<String, Box<serde_json::value::RawValue>>,
}

/// A kept run's file, opened when it is no larger than the bound.
fn open_kept(path: &Path, notes: &mut Vec<String>) -> Option<(BufReader<std::fs::File>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > RUN_FILE_BYTES {
        notes.push(format!(
            "run.json is {}, more than the {} read: the ledger, what was open and the handles' content are not shown.",
            bytes_word(meta.len()),
            bytes_word(RUN_FILE_BYTES)
        ));
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    Some((BufReader::new(file), meta.len()))
}

/// The content behind `handles` in the kept run, each cut to
/// [`CONTENT_CHARS`].
fn kept_content(path: &Path, handles: &[String]) -> BTreeMap<String, String> {
    let mut notes = Vec::new();
    let Some((reader, _)) = open_kept(path, &mut notes) else {
        return BTreeMap::new();
    };
    let kept: KeptBlobs = serde_json::from_reader(reader).unwrap_or_default();
    let mut held = kept
        .run
        .and_then(|run| run.blobs)
        .map(|blobs| blobs.held)
        .unwrap_or_default();
    handles
        .iter()
        .filter_map(|handle| {
            let raw = held.remove(handle)?;
            let value: Value = serde_json::from_str(raw.get()).ok()?;
            let text = match &value {
                Value::String(s) => s.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_default(),
            };
            Some((
                handle.clone(),
                redact(&super::drive::cut_text(&text, CONTENT_CHARS)),
            ))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The rows

/// A tagged value's tag and body: `{"model": {…}}` is `("model", {…})`,
/// `"cancel"` is `("cancel", null)`.
fn tagged(value: &Value) -> (&str, &Value) {
    match value {
        Value::String(tag) => (tag.as_str(), &Value::Null),
        Value::Object(map) if map.len() == 1 => map
            .iter()
            .next()
            .map_or(("", &Value::Null), |(k, v)| (k.as_str(), v)),
        _ => ("", &Value::Null),
    }
}

fn u64_at(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn u32_at(value: &Value, key: &str) -> u32 {
    u32::try_from(u64_at(value, key)).unwrap_or(u32::MAX)
}

fn str_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn id_at(value: &Value) -> Option<u32> {
    value
        .get("id")
        .and_then(Value::as_u64)
        .and_then(|id| u32::try_from(id).ok())
}

/// Text holding JSON, parsed; the text itself when it is not JSON.
fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

fn refusal_problem(source: Source, refusal: &Value) -> Problem {
    Problem {
        source,
        code: str_at(refusal, "code").to_owned(),
        by: String::new(),
        decision: String::new(),
        message: excerpt(str_at(refusal, "message"), MESSAGE_CHARS),
    }
}

fn tokens_of_usage(usage: &Value) -> Tokens {
    Tokens {
        input: u64_at(usage, "input_tokens"),
        output: u64_at(usage, "output_tokens"),
        cache_write: u64_at(usage, "cache_write_tokens"),
        cache_read: u64_at(usage, "cache_read_tokens"),
        reasoning: u64_at(usage, "reasoning_tokens"),
    }
}

/// A model request as a step asked it, before its answer.
#[derive(Clone, Default)]
struct Asked {
    call: ModelCall,
}

/// The state of reading a record.
#[derive(Default)]
struct Reader {
    out: Inspection,
    /// Model requests asked and not answered yet, by id.
    asked: BTreeMap<u32, Asked>,
    /// Model rows not yet joined to the step that answered them.
    model_rows: Vec<Value>,
    asks_by_prompt: BTreeMap<String, u32>,
    stage: String,
    /// Cards shown, by id, waiting for their answer.
    cards_open: BTreeMap<u32, usize>,
    /// The last value each decision was given, and by what.
    last_value: BTreeMap<String, (String, String)>,
    /// Answering events seen (reply, model, answer, child): what the guard
    /// against a run that goes round for ever counts.
    answering: u64,
    want_step: Option<u64>,
    detail_rows: Vec<Value>,
    done: Option<(String, String)>,
    end: Option<Value>,
    run_row: bool,
    model_row_count: u64,
    stages: BTreeMap<String, StageSummary>,
    stage_order: Vec<String>,
    /// The inputs the start event gave the plugin.
    inputs: Value,
    /// Model requests and items made again exactly as before, by what
    /// they were: how often, and the step of the third.
    repeats: BTreeMap<u64, Repeat>,
}

/// A request made again exactly as before.
#[derive(Default)]
struct Repeat {
    code: &'static str,
    by: String,
    count: u64,
    third: u64,
}

/// Made this often, a request made again unchanged is a fact of the run.
const REPEATED: u64 = 3;

fn hash_of(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

impl Reader {
    fn repeated(&mut self, code: &'static str, by: &str, parts: &[&str], n: u64) {
        let entry = self
            .repeats
            .entry(hash_of(parts))
            .or_insert_with(|| Repeat {
                code,
                by: by.to_owned(),
                ..Repeat::default()
            });
        entry.count += 1;
        if entry.count == REPEATED {
            entry.third = n;
        }
    }

    fn stage_mut(&mut self, stage: &str) -> &mut StageSummary {
        if !self.stages.contains_key(stage) {
            self.stage_order.push(stage.to_owned());
        }
        self.stages
            .entry(stage.to_owned())
            .or_insert_with(|| StageSummary {
                stage: stage.to_owned(),
                ..StageSummary::default()
            })
    }

    fn row(&mut self, line: usize, value: Value) {
        match str_at(&value, "record") {
            "run" => {
                self.run_row = true;
                let arm = &mut self.out.arm;
                arm.plugin = str_at(&value, "plugin").to_owned();
                arm.version = str_at(&value, "version").to_owned();
                arm.harness = str_at(&value, "harness").to_owned();
                arm.harness_digest = str_at(&value, "harness_digest").to_owned();
                arm.module_sha256 = str_at(&value, "module_sha256").to_owned();
                arm.model = str_at(&value, "model").to_owned();
                arm.capabilities = str_at(&value, "capabilities").to_owned();
            }
            "model" => {
                self.model_row_count += 1;
                self.model_rows.push(value);
            }
            "step" => self.step(value),
            "end" => self.end = Some(value),
            other => self.out.notes.push(format!(
                "record line {line}: a row of kind {other:?}, which the inspector does not read"
            )),
        }
    }

    fn step(&mut self, row: Value) {
        let n = u64_at(&row, "n");
        let (kind, body) = tagged(row.get("event").unwrap_or(&Value::Null));
        let kind = kind.to_owned();
        let answers = id_at(body);
        let mut view = StepView {
            n,
            event: kind.clone(),
            answers,
            ms: row.get("ms").and_then(Value::as_f64).unwrap_or(0.0),
            fuel: u64_at(&row, "fuel"),
            state_bytes: u64_at(&row, "state_bytes"),
            ..StepView::default()
        };
        if matches!(kind.as_str(), "reply" | "model" | "answer" | "child") {
            self.answering += 1;
        }
        // The stage: what this step answers or asks, else where the run was.
        let mut stage = if self.stage.is_empty() {
            "start".to_owned()
        } else {
            self.stage.clone()
        };
        match kind.as_str() {
            "start" => {
                let host = body.get("host").unwrap_or(&Value::Null);
                self.out.arm.vision = host.get("vision").and_then(Value::as_bool);
                self.out.arm.window = host.get("window").and_then(Value::as_bool);
                let inputs = parsed(str_at(body, "inputs"));
                view.got = format!(
                    "start: inputs {}",
                    inputs
                        .as_object()
                        .map(|m| m.keys().cloned().collect::<Vec<_>>().join(", "))
                        .unwrap_or_default()
                );
                self.inputs = inputs;
            }
            "reply" => {
                if let Some(refusal) = body.get("refusal").filter(|r| !r.is_null()) {
                    let problem = refusal_problem(Source::CallRefusal, refusal);
                    view.got = format!(
                        "reply {}: refused {}: {}",
                        answers.unwrap_or(0),
                        problem.code,
                        excerpt(&problem.message, EXCERPT_CHARS)
                    );
                    view.problems.push(problem);
                } else {
                    let seen = str_at(body, "view");
                    view.got = format!(
                        "reply {}: {}{} {}",
                        answers.unwrap_or(0),
                        bytes_word(seen.len() as u64),
                        if body.get("cut").and_then(Value::as_bool) == Some(true) {
                            " (cut)"
                        } else {
                            ""
                        },
                        excerpt(seen, 120)
                    );
                }
            }
            "model" => {
                let id = answers.unwrap_or(0);
                let mut call = self.asked.remove(&id).map(|a| a.call).unwrap_or(ModelCall {
                    id,
                    ..ModelCall::default()
                });
                let usage = body.get("usage").unwrap_or(&Value::Null);
                call.requests = u32_at(usage, "requests");
                call.tokens = tokens_of_usage(usage);
                let answer_list = body
                    .get("answers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                call.answers = u32::try_from(answer_list.len()).unwrap_or(u32::MAX);
                let refusals = body
                    .get("refusals")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                call.refused = u32::try_from(refusals.len()).unwrap_or(u32::MAX);
                for refusal in &refusals {
                    view.problems
                        .push(refusal_problem(Source::ModelRefusal, refusal));
                }
                // The model row that says what the request was.
                if let Some(at) = self.model_rows.iter().position(|r| id_at(r) == Some(id)) {
                    let model_row = self.model_rows.remove(at);
                    self.join_model_row(&mut call, &model_row, &mut view.problems);
                    if self.want_step == Some(n) {
                        self.detail_rows.push(model_row);
                    }
                }
                if !call.prompt.is_empty() {
                    stage = call.prompt.clone();
                }
                view.got = format!(
                    "model {id}: {} answer{}, {} refused · {} request{} · in {} out {}{}",
                    call.answers,
                    if call.answers == 1 { "" } else { "s" },
                    call.refused,
                    call.requests,
                    if call.requests == 1 { "" } else { "s" },
                    call.tokens.input,
                    call.tokens.output,
                    if call.cached { " · cached" } else { "" }
                );
                if let Some(first) = answer_list.first().and_then(Value::as_str) {
                    view.got.push_str(&format!(" · {}", excerpt(first, 120)));
                }
                view.model = Some(call);
            }
            "answer" | "input" => {
                let id = answers.unwrap_or(0);
                let action = str_at(body, "action").to_owned();
                let values = excerpt(str_at(body, "values"), EXCERPT_CHARS);
                view.got = format!("{kind} {id}: {action} {values}");
                if let Some(at) = self.cards_open.get(&id).copied()
                    && let Some(card) = self.out.cards.get_mut(at)
                {
                    card.answered_at = Some(n);
                    card.action = action;
                    card.values = values;
                    if kind == "answer" {
                        self.cards_open.remove(&id);
                    }
                }
            }
            "child" => {
                view.got = format!(
                    "child {}: {} {}",
                    answers.unwrap_or(0),
                    str_at(body, "outcome"),
                    excerpt(str_at(body, "result"), 120)
                );
            }
            "signal" => {
                view.got = format!("signal {}", str_at(body, "name"));
            }
            "changed" => {
                view.got = format!("changed: revision {}", u64_at(body, "revision"));
            }
            other => view.got = other.to_owned(),
        }
        // The requests.
        let requests = row
            .get("requests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for request in &requests {
            let (rkind, rbody) = tagged(request);
            let id = id_at(rbody).unwrap_or(0);
            let line = match rkind {
                "call" => {
                    self.stage_mut(&stage).calls += 1;
                    format!(
                        "call {id} {} ({}){}",
                        str_at(rbody, "entry"),
                        bytes_word(str_at(rbody, "params").len() as u64),
                        if rbody.get("dry_run").and_then(Value::as_bool) == Some(true) {
                            " dry run"
                        } else {
                            ""
                        }
                    )
                }
                "data" => format!("data {id} {}", str_at(rbody, "file")),
                "model" => {
                    let prompt = str_at(rbody, "prompt").to_owned();
                    let ask = {
                        let count = self.asks_by_prompt.entry(prompt.clone()).or_insert(0);
                        *count += 1;
                        *count
                    };
                    let values_text = str_at(rbody, "values");
                    self.repeated("ask.repeated", &prompt, &[&prompt, values_text], n);
                    let values = match parsed(values_text) {
                        Value::Object(map) => map
                            .iter()
                            .map(|(k, v)| (k.clone(), excerpt(&as_text(v), MESSAGE_CHARS)))
                            .collect(),
                        _ => BTreeMap::new(),
                    };
                    let context: Vec<String> = rbody
                        .get("context")
                        .and_then(Value::as_array)
                        .map(|c| c.iter().map(as_text).collect())
                        .unwrap_or_default();
                    let call = ModelCall {
                        id,
                        prompt: prompt.clone(),
                        schema: str_at(rbody, "schema").to_owned(),
                        samples: u32_at(rbody, "samples"),
                        asked_at: n,
                        ask,
                        values,
                        values_bytes: values_text.len() as u64,
                        context: context.clone(),
                        ..ModelCall::default()
                    };
                    stage = prompt.clone();
                    self.stage = prompt.clone();
                    let entry = self.stage_mut(&prompt);
                    entry.asks += 1;
                    if ask > 1 {
                        entry.retries += 1;
                    }
                    let line = format!(
                        "model {id} {prompt} (ask {ask}, {} sample{}, values {}, context {})",
                        call.samples,
                        if call.samples == 1 { "" } else { "s" },
                        bytes_word(call.values_bytes),
                        context.len()
                    );
                    self.asked.insert(id, Asked { call });
                    line
                }
                "decide" => {
                    let decision = rbody.get("decision").unwrap_or(&Value::Null);
                    let what = str_at(decision, "id").to_owned();
                    let recommended = str_at(rbody, "recommended").to_owned();
                    self.cards_open.insert(id, self.out.cards.len());
                    self.out.cards.push(Card {
                        id,
                        card: "decision".into(),
                        what: what.clone(),
                        shown_at: n,
                        recommended: recommended.clone(),
                        waits: "once".into(),
                        ..Card::default()
                    });
                    format!("decide {id} {what} (recommended {recommended:?})")
                }
                "item" => {
                    let layout = str_at(rbody, "layout").to_owned();
                    let waits = str_at(rbody, "waits").to_owned();
                    let data = parsed(str_at(rbody, "data"));
                    self.repeated(
                        "item.repeated",
                        &layout,
                        &[&layout, str_at(rbody, "data")],
                        n,
                    );
                    let decision = str_at(&data, "decision");
                    let what = if decision.is_empty() {
                        layout.clone()
                    } else {
                        format!("{layout} ({decision})")
                    };
                    if waits != "no" {
                        match self.cards_open.get(&id) {
                            // An item with the id of an open one replaces it.
                            Some(at) => {
                                if let Some(card) = self.out.cards.get_mut(*at) {
                                    card.what = what.clone();
                                }
                            }
                            None => {
                                self.cards_open.insert(id, self.out.cards.len());
                                self.out.cards.push(Card {
                                    id,
                                    card: "item".into(),
                                    what: what.clone(),
                                    shown_at: n,
                                    waits: waits.clone(),
                                    ..Card::default()
                                });
                            }
                        }
                    }
                    format!("item {id} {what} waits {waits}")
                }
                "record" => {
                    let decisions = rbody
                        .get("decisions")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for decision in &decisions {
                        let recorded = self.recorded(decision, &mut view.problems);
                        view.recorded.push(recorded);
                    }
                    format!(
                        "record {}",
                        decisions
                            .iter()
                            .map(|d| str_at(d, "id").to_owned())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
                "done" => {
                    let outcome = str_at(rbody, "outcome").to_owned();
                    let summary = str_at(rbody, "summary").to_owned();
                    let line = format!("done {outcome}: {}", excerpt(&summary, EXCERPT_CHARS));
                    self.done = Some((outcome, summary));
                    line
                }
                "sub" => format!("sub {id} {}", str_at(rbody, "plugin")),
                "listen" => format!("listen {id}"),
                "close" => format!("close {id}"),
                "checkpoint" => format!("checkpoint {}", excerpt(str_at(rbody, "label"), 80)),
                other => other.to_owned(),
            };
            view.requests.push(line);
        }
        view.stage = stage.clone();
        // What the stage took.
        let model = view.model.clone();
        let problems = view.problems.clone();
        let entry = self.stage_mut(&stage);
        entry.steps += 1;
        if let Some(call) = &model {
            entry.requests = entry.requests.saturating_add(call.requests);
            entry.refused = entry.refused.saturating_add(call.refused);
            if !call.cached {
                entry.tokens.add(call.tokens);
            }
            entry.model_ms += call.ms;
        }
        for problem in &problems {
            match problem.source {
                Source::CallRefusal => entry.call_refusals += 1,
                Source::Verifier => entry.verifier_refusals += 1,
                _ => {}
            }
        }
        // The summary's sums.
        let summary = &mut self.out.summary;
        summary.steps += 1;
        summary.step_ms += view.ms;
        if let Some(call) = &model {
            summary.asks += 1;
            summary.requests = summary.requests.saturating_add(call.requests);
            summary.refused = summary.refused.saturating_add(call.refused);
            summary.model_ms += call.ms;
            summary.condensed += call.turns.iter().map(|t| t.condensed).sum::<u32>();
            if call.cached {
                summary.reused.add(call.tokens);
            } else {
                summary.tokens.add(call.tokens);
            }
        }
        for problem in &problems {
            match problem.source {
                Source::CallRefusal => summary.call_refusals += 1,
                Source::Verifier => summary.verifier_refusals += 1,
                _ => {}
            }
        }
        if self.want_step == Some(n) {
            self.detail_rows.insert(0, row);
        }
        if self.out.steps.len() < KEPT_STEPS {
            self.out.steps.push(view);
        } else {
            self.out.steps_dropped += 1;
        }
    }

    /// Join the model row of a request: its turns, its time, whether the
    /// cache answered it.
    fn join_model_row(&self, call: &mut ModelCall, model_row: &Value, problems: &mut Vec<Problem>) {
        if call.prompt.is_empty() {
            call.prompt = str_at(model_row, "prompt").to_owned();
            call.schema = str_at(model_row, "schema").to_owned();
            call.samples = u32_at(model_row, "samples");
        }
        call.ms = model_row.get("ms").and_then(Value::as_f64).unwrap_or(0.0);
        call.cached = model_row.get("cached").and_then(Value::as_bool) == Some(true);
        call.sent_chars = u64_at(model_row, "sent_chars");
        let reasoning = model_row.get("reasoning").unwrap_or(&Value::Null);
        call.tokens.reasoning = u64_at(reasoning, "tokens");
        let turns = model_row
            .get("turns")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut cache = (0u64, 0u64);
        for turn in &turns {
            let mut view = TurnView {
                stop: str_at(turn, "stop").to_owned(),
                condensed: turn
                    .get("condensed")
                    .and_then(Value::as_array)
                    .map_or(0, |c| u32::try_from(c.len()).unwrap_or(u32::MAX)),
                ..TurnView::default()
            };
            for request in turn
                .get("requests")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let tokens = tokens_of_usage(request);
                cache.0 = cache.0.saturating_add(tokens.cache_write);
                cache.1 = cache.1.saturating_add(tokens.cache_read);
                let tools: Vec<String> = request
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(|t| t.iter().map(as_text).collect())
                    .unwrap_or_default();
                let stop_reason = str_at(request, "stop_reason").to_owned();
                if stop_reason == "cut_off" {
                    problems.push(Problem {
                        source: Source::Fact,
                        code: "request.cut_off".into(),
                        by: call.prompt.clone(),
                        decision: String::new(),
                        message: format!(
                            "A request of {} stopped at the output limit after {} output tokens.",
                            call.prompt, tokens.output
                        ),
                    });
                } else if tools.is_empty() && stop_reason == "end_turn" {
                    problems.push(Problem {
                        source: Source::Fact,
                        code: "request.no_tool_call".into(),
                        by: call.prompt.clone(),
                        decision: String::new(),
                        message: format!(
                            "A request of {} ended ({stop_reason}) without calling a tool.",
                            call.prompt
                        ),
                    });
                }
                view.requests.push(Sent {
                    stop_reason,
                    tokens,
                    seconds: request
                        .get("seconds")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    tools,
                });
            }
            for refused in turn
                .get("refused")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let reply = str_at(refused, "reply");
                problems.push(Problem {
                    source: Source::TurnRefusal,
                    code: reply_code(reply),
                    by: str_at(refused, "tool").to_owned(),
                    decision: String::new(),
                    message: excerpt(reply, MESSAGE_CHARS),
                });
            }
            call.turns.push(view);
        }
        call.tokens.cache_write = cache.0;
        call.tokens.cache_read = cache.1;
    }

    /// A recorded decision: its verifiers that did not pass, and whether it
    /// replaced another answer.
    fn recorded(&mut self, decision: &Value, problems: &mut Vec<Problem>) -> Recorded {
        let id = str_at(decision, "id").to_owned();
        let answer = decision.get("answer").filter(|a| !a.is_null());
        let mut recorded = Recorded {
            id: id.clone(),
            kind: str_at(decision, "kind").to_owned(),
            status: str_at(decision, "status").to_owned(),
            ..Recorded::default()
        };
        let Some(answer) = answer else {
            return recorded;
        };
        recorded.by = str_at(answer, "by").to_owned();
        let value = str_at(answer, "value").to_owned();
        recorded.value = excerpt(&value, MESSAGE_CHARS);
        for verified in answer
            .get("verified")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if verified.get("ok").and_then(Value::as_bool) == Some(true) {
                recorded.passed += 1;
            } else {
                recorded.refused += 1;
                problems.push(Problem {
                    source: Source::Verifier,
                    code: String::new(),
                    by: str_at(verified, "by").to_owned(),
                    decision: id.clone(),
                    message: excerpt(str_at(verified, "note"), MESSAGE_CHARS),
                });
            }
        }
        // Answered before with another value, by anyone but the person:
        // the earlier answer was overwritten.
        if let Some((by, before)) = self.last_value.get(&id)
            && *before != value
            && recorded.by != "person"
        {
            problems.push(Problem {
                source: Source::Fact,
                code: "decision.overwritten".into(),
                by: recorded.by.clone(),
                decision: id.clone(),
                message: format!(
                    "{id} was answered {} by {by}, then {} by {}.",
                    excerpt(before, 80),
                    excerpt(&value, 80),
                    recorded.by
                ),
            });
        }
        self.last_value.insert(id, (recorded.by.clone(), value));
        recorded
    }
}

/// The code a refused call's reply carries (`{"code": …}`), or the first
/// problem's place (`{"problems": [{"at": …}]}`) as `problems`.
fn reply_code(reply: &str) -> String {
    let value = parsed(reply);
    if let Some(code) = value.get("code").and_then(Value::as_str) {
        return code.to_owned();
    }
    if value.get("problems").is_some() {
        return "answer.problems".into();
    }
    String::new()
}

/// Inspect the run kept in `folder`.
pub fn inspect(folder: &Path, options: &Options) -> Inspection {
    let mut reader = Reader {
        want_step: options.step,
        ..Reader::default()
    };
    reader.out.format = FORMAT;
    reader.out.name = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let record_path = folder.join(super::RECORD_FILE);
    match std::fs::File::open(&record_path) {
        Ok(file) => {
            for line in BoundedLines::new(BufReader::new(file), RECORD_LINE_BYTES) {
                match line {
                    Line::Text(_, text) if text.trim().is_empty() => {}
                    Line::Text(n, text) => match serde_json::from_str::<Value>(&text) {
                        Ok(value) => reader.row(n, value),
                        Err(e) => reader
                            .out
                            .notes
                            .push(format!("record line {n} does not read as JSON: {e}")),
                    },
                    Line::TooLong(n) => reader.out.notes.push(format!(
                        "record line {n} is longer than {} and was skipped.",
                        bytes_word(RECORD_LINE_BYTES as u64)
                    )),
                    Line::Broken(n, why) => reader
                        .out
                        .notes
                        .push(format!("record line {n} could not be read: {why}")),
                }
            }
        }
        Err(_) => reader
            .out
            .notes
            .push("The folder holds no record.jsonl: no step of the run was kept.".into()),
    }
    let Reader {
        mut out,
        asked,
        done,
        end,
        run_row,
        model_row_count,
        answering,
        stages,
        stage_order,
        detail_rows,
        inputs: start_inputs,
        repeats,
        ..
    } = reader;
    // Requests made again unchanged: a fact on the step of the third.
    for repeat in repeats.into_values().filter(|r| r.count >= REPEATED) {
        let what = if repeat.code == "ask.repeated" {
            format!(
                "The plugin asked the model {} with the same values {} times: nothing new reached it between the asks.",
                repeat.by, repeat.count
            )
        } else {
            format!(
                "The plugin showed the item {} with the same data {} times.",
                repeat.by, repeat.count
            )
        };
        let at = out
            .steps
            .iter()
            .position(|s| s.n == repeat.third)
            .or(out.steps.len().checked_sub(1));
        if let Some(step) = at.and_then(|at| out.steps.get_mut(at)) {
            step.problems.push(Problem {
                source: Source::Fact,
                code: repeat.code.into(),
                by: repeat.by,
                decision: String::new(),
                message: what,
            });
        }
    }
    out.stages = stage_order
        .iter()
        .filter_map(|s| stages.get(s).cloned())
        .collect();
    if !run_row && out.summary.steps > 0 {
        out.notes.push(
            "The record has no run row (an older build): the arm is read from run.json.".into(),
        );
    }
    if model_row_count == 0 && out.summary.asks > 0 {
        out.notes.push(
            "The record has no model rows (an older build): the requests' time, conversations and cache use are unknown.".into(),
        );
    }
    let has_turns = out
        .steps
        .iter()
        .any(|s| s.model.as_ref().is_some_and(|m| !m.turns.is_empty()));
    if model_row_count > 0 && !has_turns {
        out.notes.push(
            "The model rows keep no conversations (an older build): each request's stop reason, cache tokens and refused calls are unknown.".into(),
        );
    }
    // The kept run.
    let kept_path = folder.join(super::RUN_FILE);
    let mut kept = Kept::default();
    let mut kept_bytes = 0;
    if let Some((file, bytes)) = open_kept(&kept_path, &mut out.notes) {
        kept_bytes = bytes;
        match serde_json::from_reader::<_, Kept>(file) {
            Ok(read) => kept = read,
            Err(e) => out.notes.push(format!("run.json does not read: {e}")),
        }
    } else if !kept_path.exists() {
        out.notes.push("The folder holds no run.json.".into());
    }
    if let Some(on) = &kept.on {
        let arm = &mut out.arm;
        let fill = |field: &mut String, key: &str| {
            if field.is_empty() {
                *field = str_at(on, key).to_owned();
            }
        };
        fill(&mut arm.plugin, "plugin");
        fill(&mut arm.version, "version");
        fill(&mut arm.harness, "harness");
        fill(&mut arm.harness_digest, "harness_digest");
        fill(&mut arm.module_sha256, "module_sha256");
        fill(&mut arm.model, "model");
    }
    // The score of a bench case.
    let score = small_json(
        &folder.join(super::bench::SCORE_FILE),
        SMALL_FILE_BYTES,
        &mut out.notes,
    );
    if let Some(score) = &score {
        out.case = Some(CaseFacts {
            case: str_at(score, "case").to_owned(),
            split: str_at(score, "split").to_owned(),
            ended: str_at(score, "ended").to_owned(),
            right: score.get("right").and_then(Value::as_bool) == Some(true),
            missing: score
                .get("missing")
                .and_then(Value::as_array)
                .map(|m| m.iter().map(as_text).collect())
                .unwrap_or_default(),
            why: excerpt(str_at(score, "why"), MESSAGE_CHARS),
        });
        if out.summary.seconds.is_none() {
            out.summary.seconds = score.get("seconds").and_then(Value::as_f64);
        }
    }
    // What the run worked on.
    let given = kept
        .on
        .as_ref()
        .and_then(|on| on.get("given"))
        .filter(|g| g.is_object())
        .unwrap_or(&start_inputs);
    let named = options
        .subject_input
        .as_ref()
        .and_then(|input| given.get(input))
        .map(|v| excerpt(&as_text(v), 120));
    let first_text = given
        .as_object()
        .and_then(|g| g.values().find_map(|v| v.as_str().map(|s| excerpt(s, 120))));
    out.subject = match &out.case {
        Some(case) if !case.case.is_empty() => case.case.clone(),
        _ => named.or(first_text).unwrap_or_else(|| out.name.clone()),
    };
    // The ledger as the run left it.
    if let Some(ledger) = kept.run.as_ref().and_then(|r| r.ledger.as_ref()) {
        let decisions = ledger
            .get("decisions")
            .or_else(|| ledger.get("held"))
            .cloned()
            .unwrap_or(Value::Null);
        let list: Vec<Value> = match decisions {
            Value::Array(list) => list,
            Value::Object(map) => map.into_iter().map(|(_, v)| v).collect(),
            _ => Vec::new(),
        };
        let mut scratch = Reader::default();
        let mut ignored = Vec::new();
        for decision in &list {
            out.decisions.push(scratch.recorded(decision, &mut ignored));
        }
    } else {
        // Rebuilt from what the steps recorded: the last of each.
        let mut last: BTreeMap<String, Recorded> = BTreeMap::new();
        for step in &out.steps {
            for recorded in &step.recorded {
                last.insert(recorded.id.clone(), recorded.clone());
            }
        }
        out.decisions = last.into_values().collect();
    }
    for decision in &out.decisions {
        *out.summary
            .decisions
            .entry(decision.status.clone())
            .or_insert(0) += 1;
    }
    // What was open.
    if let Some(run) = &kept.run {
        out.summary.open_at_end = run
            .open
            .iter()
            .map(|(id, kind)| format!("{id} {}", tagged_word(kind)))
            .collect();
    } else {
        out.summary.open_at_end = asked.keys().map(|id| format!("{id} model")).collect();
    }
    // How it ended.
    end_of(&mut out, end.as_ref(), done, &kept, answering, kept_bytes);
    // The whole text of one step.
    if let Some(n) = options.step {
        let mut rows = detail_rows.into_iter();
        match rows.next() {
            Some(row) => {
                let model_row = rows.next();
                let mut handles: Vec<String> = Vec::new();
                collect_handles(&row, &mut handles);
                if let Some(model_row) = &model_row {
                    collect_handles(model_row, &mut handles);
                }
                handles.sort();
                handles.dedup();
                let content = kept_content(&kept_path, &handles);
                out.detail = Some(StepDetail {
                    n,
                    row: redact_value(row),
                    model_row: model_row.map(redact_value),
                    content,
                });
            }
            None => out.notes.push(format!("The record holds no step {n}.")),
        }
    }
    out
}

/// A `{"kind": …}` or `"kind"` value's word.
fn tagged_word(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => {
            let (tag, body) = tagged(other);
            match body {
                Value::String(s) => format!("{tag} {s}"),
                _ => tag.to_owned(),
            }
        }
    }
}

/// The handles a row names: the event's, a model request's context, a
/// data request's file.
fn collect_handles(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) if s.starts_with("blob:") && s.len() < 32 => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| collect_handles(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_handles(v, out)),
        _ => {}
    }
}

fn redact_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        Value::Object(map) => {
            Value::Object(map.into_iter().map(|(k, v)| (k, redact_value(v))).collect())
        }
        other => other,
    }
}

/// How the run ended: the end row, else the plugin's `done`, else the kept
/// run's end, else worked out from what it left.
fn end_of(
    out: &mut Inspection,
    end: Option<&Value>,
    done: Option<(String, String)>,
    kept: &Kept,
    answering: u64,
    kept_bytes: u64,
) {
    let scored = out
        .case
        .as_ref()
        .filter(|c| !c.why.is_empty())
        .map(|c| (c.ended.clone(), c.why.clone()));
    let summary = &mut out.summary;
    if let Some(end) = end {
        summary.outcome = str_at(end, "outcome").to_owned();
        summary.ended_by = match (str_at(end, "by"), summary.outcome.as_str()) {
            ("plugin", "cancelled") => "person".into(),
            (by, _) => by.to_owned(),
        };
        summary.why = excerpt(str_at(end, "why"), MESSAGE_CHARS);
        summary.seconds = end.get("seconds").and_then(Value::as_f64);
        let usage = end.get("usage").unwrap_or(&Value::Null);
        // The end row's usage is the run's whole: cache tokens included.
        let whole = tokens_of_usage(usage);
        if whole.cache_write > 0 || whole.cache_read > 0 {
            summary.tokens.cache_write = whole.cache_write;
            summary.tokens.cache_read = whole.cache_read;
        }
        summary.warnings = end
            .get("warnings")
            .and_then(Value::as_array)
            .map(|w| {
                w.iter()
                    .map(|t| excerpt(&as_text(t), MESSAGE_CHARS))
                    .collect()
            })
            .unwrap_or_default();
        return;
    }
    out.notes
        .push("The record has no end row (an older build, or a run that is still going).".into());
    if let Some((outcome, why)) = done {
        summary.ended_by = if outcome == "cancelled" {
            "person".into()
        } else {
            "plugin".into()
        };
        summary.outcome = outcome;
        summary.why = excerpt(&why, MESSAGE_CHARS);
        return;
    }
    // A bench case the host ended: its score says why.
    if let Some((ended, why)) = scored {
        summary.outcome = if ended.is_empty() {
            "failed".into()
        } else {
            ended
        };
        summary.ended_by = "host".into();
        summary.why = why;
        return;
    }
    let run = kept.run.as_ref();
    if let Some(ended) = run.and_then(|r| r.ended.as_ref()).filter(|e| !e.is_null()) {
        summary.outcome = str_at(ended, "outcome").to_owned();
        summary.ended_by = if summary.outcome == "cancelled" {
            "person".into()
        } else {
            "plugin".into()
        };
        summary.why = excerpt(str_at(ended, "summary"), MESSAGE_CHARS);
        return;
    }
    summary.inferred = true;
    let Some(run) = run else {
        summary.outcome = "unknown".into();
        summary.ended_by = "unknown".into();
        summary.why = if summary.steps == 0 {
            "Nothing of the run was kept: it stopped before its first step (a document that could not be attached, a plugin that could not start), or it was never kept.".into()
        } else {
            "The run.json is missing: how the run ended is unknown.".into()
        };
        return;
    };
    let person_only = !run.open.is_empty()
        && run.open.values().all(|kind| {
            let word = tagged_word(kind);
            word.starts_with("decide") || word.starts_with("item") || word.starts_with("listen")
        });
    let met = run.met.len() as u64;
    // The person's limits are not kept with the run; at the default
    // step limit, it is what stopped it whatever was open.
    let limit = crate::settings::PluginLimits::default().steps;
    if run.steps >= limit {
        summary.outcome = "failed".into();
        summary.ended_by = "host".into();
        summary.why = format!(
            "The run took {} steps, the most this plugin may take by default, so it was most likely stopped at its step limit.",
            run.steps
        );
    } else if person_only {
        summary.outcome = "waiting".into();
        summary.ended_by = "waiting".into();
        summary.why =
            "It waits for the person (or the app closed while it waited): only cards are open."
                .into();
    } else if run.open.is_empty() {
        summary.outcome = "unknown".into();
        summary.ended_by = "unknown".into();
        summary.why = "Nothing is open and no end was kept.".into();
    } else if met == answering {
        summary.outcome = "failed".into();
        summary.ended_by = "host".into();
        // The guard records each answer it lets through; one it stopped
        // was not added. Limits are checked first: a run under the least
        // step limit (100) whose kept content is under the least content
        // limit (1 MiB) was stopped by the guard.
        summary.why = if run.steps < 100 && kept_bytes < 1024 * 1024 {
            format!(
                "The host stopped the run before delivering the answer to {}: the plugin got the same answer in the same state a second time (the guard against a run that goes round for ever).",
                summary.open_at_end.join(", ")
            )
        } else {
            format!(
                "The host stopped the run before delivering the answer to {}: the plugin got the same answer in the same state a second time, or a step or content limit was reached.",
                summary.open_at_end.join(", ")
            )
        };
    } else if met == answering + 1 {
        summary.outcome = "failed".into();
        summary.ended_by = "host".into();
        summary.why = format!(
            "The plugin's step failed on the answer to {}: the module refused it, broke a bound, or asked for nothing.",
            summary.open_at_end.join(", ")
        );
    } else {
        summary.outcome = "unknown".into();
        summary.ended_by = "unknown".into();
        summary.why = format!(
            "The run stopped with {} open; the record does not say why.",
            summary.open_at_end.join(", ")
        );
    }
}

/// The inspection as text: the summary, where the attempts went, the cards
/// and the timeline (or one step's whole text).
pub fn text(inspection: &Inspection) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let arm = &inspection.arm;
    let short = |digest: &str| {
        let d = digest.strip_prefix("sha256:").unwrap_or(digest);
        d.chars().take(12).collect::<String>()
    };
    let _ = writeln!(
        s,
        "Run      {} {} · harness {} ({}) · module {} · model {}",
        or_dash(&arm.plugin),
        arm.version,
        or_dash(&arm.harness),
        short(&arm.harness_digest),
        short(&arm.module_sha256),
        or_dash(&arm.model)
    );
    if let Some(vision) = arm.vision {
        let _ = writeln!(
            s,
            "Host     vision {} · window {}",
            if vision { "yes" } else { "no" },
            if arm.window == Some(true) {
                "yes"
            } else {
                "no"
            }
        );
    }
    let _ = write!(s, "Subject  {}", inspection.subject);
    if let Some(case) = &inspection.case {
        let _ = write!(
            s,
            " · case {} ({}) {}",
            case.case,
            case.split,
            if case.right { "right" } else { "not right" }
        );
        if !case.missing.is_empty() {
            let _ = write!(s, " · missing {}", case.missing.join(", "));
        }
    }
    s.push('\n');
    let sum = &inspection.summary;
    let _ = writeln!(
        s,
        "Outcome  {} · ended by {}{}",
        sum.outcome,
        sum.ended_by,
        if sum.inferred { " (inferred)" } else { "" }
    );
    if !sum.why.is_empty() {
        let _ = writeln!(s, "Why      {}", sum.why);
    }
    let _ = writeln!(
        s,
        "Spent    {} steps · {} model asks, {} requests, {} samples refused · tokens in {} out {} cache write {} read {} reasoning {}",
        sum.steps,
        sum.asks,
        sum.requests,
        sum.refused,
        sum.tokens.input,
        sum.tokens.output,
        sum.tokens.cache_write,
        sum.tokens.cache_read,
        sum.tokens.reasoning
    );
    let _ = write!(
        s,
        "Time     model {:.1} s · plugin steps {:.2} s",
        sum.model_ms / 1000.0,
        sum.step_ms / 1000.0
    );
    if let Some(seconds) = sum.seconds {
        let _ = write!(s, " · wall {seconds:.0} s");
    }
    s.push('\n');
    if sum.reused != Tokens::default() {
        let _ = writeln!(
            s,
            "Cached   in {} out {} answered from the cache (not spent)",
            sum.reused.input, sum.reused.output
        );
    }
    let _ = writeln!(
        s,
        "Refused  {} calls · {} verifier results · {} condensings",
        sum.call_refusals, sum.verifier_refusals, sum.condensed
    );
    if !sum.open_at_end.is_empty() {
        let _ = writeln!(s, "Open     {}", sum.open_at_end.join(", "));
    }
    if !sum.decisions.is_empty() {
        let counts: Vec<String> = sum
            .decisions
            .iter()
            .map(|(status, n)| format!("{n} {status}"))
            .collect();
        let _ = writeln!(s, "Ledger   {}", counts.join(", "));
    }
    for warning in &sum.warnings {
        let _ = writeln!(s, "Warning  {warning}");
    }
    for note in &inspection.notes {
        let _ = writeln!(s, "Note     {note}");
    }
    if let Some(detail) = &inspection.detail {
        let _ = writeln!(s, "\nStep {}", detail.n);
        let _ = writeln!(
            s,
            "{}",
            serde_json::to_string_pretty(&expand(&detail.row)).unwrap_or_default()
        );
        if let Some(model_row) = &detail.model_row {
            let _ = writeln!(s, "\nIts model row");
            let _ = writeln!(
                s,
                "{}",
                serde_json::to_string_pretty(&expand(model_row)).unwrap_or_default()
            );
        }
        for (handle, content) in &detail.content {
            let _ = writeln!(s, "\n{handle}\n{content}");
        }
        return s;
    }
    if !inspection.stages.is_empty() {
        let _ = writeln!(s, "\nWhere the attempts went");
        let _ = writeln!(
            s,
            "  {:<22} {:>6} {:>5} {:>5} {:>7} {:>7} {:>6} {:>7} {:>8} {:>9} {:>8} {:>8}",
            "stage",
            "steps",
            "asks",
            "reqs",
            "refused",
            "retries",
            "calls",
            "c.refus",
            "v.refus",
            "in",
            "out",
            "model s"
        );
        for stage in &inspection.stages {
            let _ = writeln!(
                s,
                "  {:<22} {:>6} {:>5} {:>5} {:>7} {:>7} {:>6} {:>7} {:>8} {:>9} {:>8} {:>8.1}",
                excerpt(&stage.stage, 22),
                stage.steps,
                stage.asks,
                stage.requests,
                stage.refused,
                stage.retries,
                stage.calls,
                stage.call_refusals,
                stage.verifier_refusals,
                stage.tokens.input,
                stage.tokens.output,
                stage.model_ms / 1000.0
            );
        }
    }
    if !inspection.cards.is_empty() {
        let _ = writeln!(s, "\nCards");
        for card in &inspection.cards {
            let answered = match card.answered_at {
                Some(at) => format!("→ {} {} (step {at})", card.action, card.values),
                None => "→ not answered".into(),
            };
            let _ = writeln!(
                s,
                "  step {:>5}  {} {} {}{}",
                card.shown_at,
                card.card,
                card.what,
                if card.recommended.is_empty() {
                    String::new()
                } else {
                    format!("recommended {:?} ", card.recommended)
                },
                answered
            );
        }
    }
    let _ = writeln!(s, "\nTimeline");
    for step in &inspection.steps {
        let _ = writeln!(
            s,
            "  {:>5} {:<18} {}",
            step.n,
            excerpt(&step.stage, 18),
            step.got
        );
        for request in &step.requests {
            let _ = writeln!(s, "  {:>5} {:<18}   → {request}", "", "");
        }
        if let Some(call) = &step.model {
            for (k, turn) in call.turns.iter().enumerate() {
                let stops: Vec<String> = turn
                    .requests
                    .iter()
                    .map(|r| {
                        format!(
                            "{}[{}]{}",
                            r.stop_reason,
                            r.tools.join(" "),
                            if r.tokens.cache_read > 0 {
                                format!(" cache {}", r.tokens.cache_read)
                            } else {
                                String::new()
                            }
                        )
                    })
                    .collect();
                let _ = writeln!(
                    s,
                    "  {:>5} {:<18}   · sample {}: {} · {}{}",
                    "",
                    "",
                    k + 1,
                    stops.join(", "),
                    turn.stop,
                    if turn.condensed > 0 {
                        format!(" · condensed {}", turn.condensed)
                    } else {
                        String::new()
                    }
                );
            }
        }
        for problem in &step.problems {
            let _ = writeln!(
                s,
                "  {:>5} {:<18}   ! {}{}{}: {}",
                "",
                "",
                problem.source.word(),
                if problem.code.is_empty() {
                    String::new()
                } else {
                    format!(" {}", problem.code)
                },
                if problem.by.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", problem.by)
                },
                excerpt(&problem.message, EXCERPT_CHARS)
            );
        }
    }
    if inspection.steps_dropped > 0 {
        let _ = writeln!(
            s,
            "  … {} more steps not kept (at most {KEPT_STEPS})",
            inspection.steps_dropped
        );
    }
    s
}

fn or_dash(text: &str) -> &str {
    if text.is_empty() { "-" } else { text }
}

/// A row with the text that holds JSON (an event's view, a request's
/// values) opened, so it reads.
fn expand(value: &Value) -> Value {
    match value {
        Value::String(s)
            if (s.starts_with('{') && s.ends_with('}'))
                || (s.starts_with('[') && s.ends_with(']')) =>
        {
            serde_json::from_str::<Value>(s)
                .map(|v| expand(&v))
                .unwrap_or_else(|_| value.clone())
        }
        Value::Array(items) => Value::Array(items.iter().map(expand).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), expand(v))).collect())
        }
        other => other.clone(),
    }
}

/// The bounded lines of `text`, for tests of the bound.
#[cfg(test)]
pub(crate) fn lines_of(text: &[u8], max: usize) -> Vec<Line> {
    BoundedLines::new(BufReader::with_capacity(7, text), max).collect()
}
