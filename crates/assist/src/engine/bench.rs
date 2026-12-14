//! Measuring a plugin's harness on a corpus (`docs/decision-engine.md`,
//! slice T1; the design's "Tuning and testing").
//!
//! A **case** is a folder with the run's inputs and the **truth per
//! decision**: which value each decision should come to. A run of the
//! plugin on the case leaves a ledger; [`score`] holds every decision that
//! has a truth to it, by decision kind: right, wrong, handed to the
//! person, unverified. An accepted report is not a score.
//!
//! - The bench's person is an [`Oracle`]: a decision that reaches the
//!   person is answered with its truth, so the run goes on, and counts as
//!   handed to the person.
//! - Model answers are cached by request ([`ModelCache`]): the same
//!   prompt, values, context, schema and model give the kept answer, so a
//!   corpus run again after a change asks the model only what changed.
//! - [`results`] gathers the scores of a corpus into the harness's
//!   `results.json`, naming the model, the harness's files and the module
//!   it measured. Cases of the `held` split count in the totals only:
//!   [`table`] prints no detail of them.
use super::bundle::{Bundle, Harness};
use super::drive::{End, ModelAnswered, Shown, Waited};
use super::host::{Person, PluginOutcome, PluginRun, run_plugin};
use super::run::Open;
use crate::model::ModelBackend;
use crate::run::RunConfig;
use crate::workflow::InputType;
use crate::workflow::plugin::{
    BranchScore, HARNESS_FORMAT, KindScore, Medians, RESULTS_FILE, Results, SplitScore,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sparksmith_automation::{Grant, Session};
use sparksmith_generator_abi::step::{Decision, Outcome, Status, Waits};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A case's file in its folder.
pub const CASE_FILE: &str = "case.json";
/// A case's score, written beside its kept run.
pub const SCORE_FILE: &str = "score.json";
/// The project as the case's run left it, drafts included, beside its
/// score: what an independent check of the part reads.
pub const PROJECT_FILE: &str = "project.sparksmith";

/// Which part of the corpus a case belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// What a harness is tuned on.
    Train,
    /// What a change is judged on.
    Dev,
    /// What nobody tunes on: its cases give totals only.
    Held,
}

/// How the bench's person answers what reaches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answers {
    /// A decision with the case's truth; an item only when its data names
    /// a decision with a truth (else the run waits).
    #[default]
    Truth,
    /// Every card as it recommends itself, for measuring a run headless
    /// to its end: a decision with its recommended value, an item with its
    /// layout's primary action and nothing changed. Never the case's
    /// truth, so a decision answered this way scores as the model left it.
    Recommended,
}

/// A card that reached the bench's person, and how it was answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    /// `decision` or `item`.
    pub card: String,
    /// The decision's id, or the item's layout.
    pub what: String,
    /// The value chosen, or the item's action; empty when it was not
    /// answered (the run waited).
    pub chosen: String,
    /// Where the answer came from: `truth`, `recommended`, `first` (the
    /// first candidate, when the recommended value is none of them),
    /// `primary` (the item's primary action), `none`, or `stall` (the same
    /// card came back unchanged more than [`STALL_AFTER`] times: the run
    /// made no progress, and it was left waiting).
    pub by: String,
}

/// What one decision should come to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Truth {
    /// The decision's id; `*` stands for one segment between `/`
    /// (`pin/*/function/*/direction`).
    pub decision: String,
    pub value: String,
    /// For a whole number: how far the answer may be from `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<u64>,
    /// Where the truth comes from: a vendor's data file, a page, a hand
    /// check.
    pub source: String,
}

/// One case of a corpus (`case.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub split: Split,
    /// The run's inputs by name. A `files` input lists files of the case's
    /// folder.
    pub inputs: Map<String, Value>,
    pub truth: Vec<Truth>,
    /// What the case's project holds before the run, as the entries that
    /// make it: each called on the fresh session, in order, before the
    /// plugin starts (for example a `library.generate_part` that puts the
    /// part a case expects to find into the library). The case's own data,
    /// never a starter set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<SetupCall>,
    /// Per-prompt reasoning overrides for this case (`prompt_name -> level`),
    /// taking precedence over the harness policies and connection default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning: BTreeMap<String, crate::model::reasoning::Reasoning>,
}

/// One entry a case calls to set its project up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupCall {
    pub entry: String,
    #[serde(default)]
    pub params: Map<String, Value>,
}

/// Most setup calls one case makes.
pub const MAX_SETUP: usize = 32;

/// Call `case`'s setup entries on `session` through the front door, as the
/// corpus's caller; each that takes the document's revision is given the
/// current one. A refused call refuses the case, naming it.
pub fn set_up(case: &Case, session: &mut Session, grant: &Grant) -> Result<(), String> {
    if case.setup.len() > MAX_SETUP {
        return Err(format!("case {}: at most {MAX_SETUP} setup calls", case.id));
    }
    for call in &case.setup {
        let reply = crate::desk::Desk::call(
            session,
            grant,
            None,
            &call.entry,
            Value::Object(call.params.clone()),
        );
        if reply["ok"] != true {
            return Err(format!(
                "case {}: its setup call {} was refused: {}",
                case.id, call.entry, reply["error"]
            ));
        }
    }
    Ok(())
}

impl Case {
    /// Read the case in `folder`; its `files` inputs, named in `files`,
    /// become paths in the folder.
    pub fn load(folder: &Path, files: &[&str]) -> Result<Self, String> {
        let path = folder.join(CASE_FILE);
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut case: Self =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        // The id names a folder of the run's output.
        let plain = !case.id.is_empty()
            && case.id.len() <= 64
            && case
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !plain {
            return Err(format!(
                "{}: a case's id is 1 to 64 letters, digits, '-' and '_'",
                path.display()
            ));
        }
        for name in files {
            if let Some(Value::Array(list)) = case.inputs.get_mut(*name) {
                for file in list {
                    if let Some(relative) = file.as_str() {
                        *file = json!(folder.join(relative).to_string_lossy());
                    }
                }
            }
        }
        Ok(case)
    }

    /// The truth for the decision `id`: the first whose pattern fits.
    pub fn expected(&self, id: &str) -> Option<&Truth> {
        self.truth.iter().find(|truth| fits(&truth.decision, id))
    }
}

fn fits(pattern: &str, id: &str) -> bool {
    let mut wanted = pattern.split('/');
    let mut got = id.split('/');
    loop {
        match (wanted.next(), got.next()) {
            (None, None) => return true,
            (Some(w), Some(g)) if w == "*" || w == g => {}
            _ => return false,
        }
    }
}

/// How one decision came out against its truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Right,
    Wrong,
    /// The person answered it.
    Person,
    /// Answered, and no verifier passed.
    Unverified,
}

/// The mark of `decision` against `truth`; `None` for one still open.
pub fn mark(decision: &Decision, truth: &Truth) -> Option<Mark> {
    let answer = decision.answer.as_ref()?;
    if answer.by == "person" {
        return Some(Mark::Person);
    }
    if decision.status == Status::Unverified {
        return Some(Mark::Unverified);
    }
    Some(if holds(&answer.value, truth) {
        Mark::Right
    } else {
        Mark::Wrong
    })
}

/// Whether `value` is what `truth` says: the same text, or a whole number
/// within its tolerance.
pub fn holds(value: &str, truth: &Truth) -> bool {
    value == truth.value
        || match (
            truth.tolerance,
            value.parse::<i64>(),
            truth.value.parse::<i64>(),
        ) {
            (Some(tolerance), Ok(got), Ok(wanted)) => got.abs_diff(wanted) <= tolerance,
            _ => false,
        }
}

/// What a run on one case came to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseScore {
    pub case: String,
    pub split: Split,
    /// Decision kind → how its decisions with a truth came out.
    pub kinds: BTreeMap<String, KindScore>,
    /// Truths no decision of the ledger answered, by their pattern.
    pub missing: Vec<String>,
    /// The run ended made, every truth has its decision, and none is
    /// wrong or unverified.
    pub right: bool,
    /// How the run ended: `made`, `partial`, `cancelled`, `failed`, or
    /// `waiting` when it needed a person the bench is not.
    pub ended: String,
    /// The path the plugin says the case took (its result's `path`).
    pub path: String,
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Prompt tokens written to and read from the provider's cache, as its
    /// replies report them (not in `input_tokens`); what a run costs needs
    /// them.
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    pub seconds: u32,
    /// Of its output, the reasoning and the answer (reasoning tokens when
    /// the server reports them, characters of each always).
    #[serde(default)]
    pub reasoning: super::drive::Reasoning,
    /// The cards that reached the bench's person, in order, and how each
    /// was answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<Card>,
    /// Why the run failed, when the host ended it (its files could not be
    /// attached, the module failed); a plugin's own failure is in its
    /// summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// Score a run on `case` from what it left: its ledger against the
/// truth, and its measurement ([`super::measure::measure`] of its record)
/// for what it spent, in all and per decision kind.
pub fn score(
    case: &Case,
    outcome: &PluginOutcome,
    measured: &super::measure::Measure,
) -> CaseScore {
    let mut kinds: BTreeMap<String, KindScore> = BTreeMap::new();
    let mut every = true;
    let mut answered = vec![false; case.truth.len()];
    for decision in outcome.ledger.decisions() {
        let Some(at) = case
            .truth
            .iter()
            .position(|truth| fits(&truth.decision, &decision.id))
        else {
            continue;
        };
        let Some(mark) = mark(decision, &case.truth[at]) else {
            continue;
        };
        answered[at] = true;
        let score = kinds.entry(decision.kind.clone()).or_default();
        match mark {
            Mark::Right => score.right += 1,
            Mark::Wrong => score.wrong += 1,
            Mark::Person => score.person += 1,
            Mark::Unverified => score.unverified += 1,
        }
        // A decision the person took is counted, and is not a fault of
        // the result.
        every &= matches!(mark, Mark::Right | Mark::Person);
    }
    for (kind, spent) in &measured.kinds {
        let score = kinds.entry(kind.clone()).or_default();
        score.requests = spent.spent.requests;
        score.input_tokens = spent.spent.input_tokens;
        score.output_tokens = spent.spent.output_tokens;
    }
    let missing: Vec<String> = case
        .truth
        .iter()
        .zip(&answered)
        .filter(|(_, answered)| !**answered)
        .map(|(truth, _)| truth.decision.clone())
        .collect();
    let (ended, path, made) = match &outcome.end {
        End::Ended(ended) => (
            match ended.outcome {
                Outcome::Made => "made",
                Outcome::Partial => "partial",
                Outcome::Cancelled => "cancelled",
                Outcome::Failed => "failed",
            },
            serde_json::from_str::<Value>(&ended.result)
                .ok()
                .and_then(|result| result["path"].as_str().map(str::to_owned))
                .unwrap_or_default(),
            ended.outcome == Outcome::Made,
        ),
        End::Waiting => ("waiting", String::new(), false),
        End::Failed(_) => ("failed", String::new(), false),
    };
    CaseScore {
        case: case.id.clone(),
        split: case.split,
        right: made && every && missing.is_empty(),
        kinds,
        missing,
        ended: ended.into(),
        path,
        requests: measured.totals.requests,
        input_tokens: measured.totals.input_tokens,
        output_tokens: measured.totals.output_tokens,
        cache_write_tokens: outcome.facts.cache_write_tokens,
        cache_read_tokens: outcome.facts.cache_read_tokens,
        reasoning: measured.reasoning,
        seconds: outcome
            .facts
            .elapsed_seconds
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32,
        cards: Vec::new(),
        why: match &outcome.end {
            End::Failed(why) => Some(why.clone()),
            _ => None,
        },
    }
}

/// The bench's person: a decision that reaches it is answered with the
/// case's truth, so the run goes on and the decision counts as handed to
/// the person. An item that waits and whose data names the decision it
/// answers (`"decision": id`) is answered with the action whose id is that
/// decision's truth. An item it cannot answer leaves the run waiting.
/// With [`Answers::Recommended`] it answers every card as the card
/// recommends itself, never with the truth. Either way it records each card
/// that reached it ([`Card`]).
pub struct Oracle<'a> {
    case: &'a Case,
    /// What is open and answered: the id, the action, its values.
    asked: Vec<(u32, String, Value)>,
    answers: Answers,
    /// Each item layout's primary action (else its first), by layout name.
    primary: BTreeMap<String, String>,
    /// The cards that reached it, in order.
    pub cards: Vec<Card>,
    /// Each card as shown (its decision, or its layout and data), and how
    /// often.
    seen: BTreeMap<String, usize>,
}

/// How many times the same card, unchanged, is answered before the bench's
/// person stops: a run that shows it again after that has made no progress
/// (a stall), and it is left waiting there.
pub const STALL_AFTER: usize = 5;

impl<'a> Oracle<'a> {
    /// Answers with the case's truth ([`Answers::Truth`]).
    pub fn new(case: &'a Case) -> Self {
        Self {
            case,
            asked: Vec::new(),
            answers: Answers::Truth,
            primary: BTreeMap::new(),
            cards: Vec::new(),
            seen: BTreeMap::new(),
        }
    }

    /// Answers as `answers` says; an item's primary action is read from
    /// `bundle`'s item layouts.
    pub fn answering(case: &'a Case, answers: Answers, bundle: &Bundle) -> Self {
        let primary = bundle
            .data
            .keys()
            .filter_map(|path| {
                let name = path.strip_prefix(ITEM_LAYOUTS)?.strip_suffix(".json")?;
                let action = layout_primary_action(bundle, name)?;
                Some((name.to_owned(), action))
            })
            .collect();
        Self {
            answers,
            primary,
            ..Self::new(case)
        }
    }

    /// Whether this card, as shown, came back unchanged more often than
    /// [`STALL_AFTER`]: then it is recorded as a stall and not answered.
    fn stalled(&mut self, card: &str, what: &str, shown: String) -> bool {
        let seen = self.seen.entry(shown).or_insert(0);
        *seen += 1;
        if *seen > STALL_AFTER {
            self.card(card, what, "", "stall");
            return true;
        }
        false
    }

    fn card(&mut self, card: &str, what: &str, chosen: &str, by: &str) {
        self.cards.push(Card {
            card: card.into(),
            what: what.into(),
            chosen: chosen.into(),
            by: by.into(),
        });
    }
}

/// Where a bundle keeps its item layouts, one `<name>.json` each.
pub(crate) const ITEM_LAYOUTS: &str = "data/items/";

/// Primary (or first) action id of `layout` in `bundle`, if declared.
pub(crate) fn layout_primary_action(bundle: &Bundle, layout: &str) -> Option<String> {
    let bytes = bundle.data.get(&format!("{ITEM_LAYOUTS}{layout}.json"))?;
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    let actions = parsed["actions"].as_array()?;
    let action = actions
        .iter()
        .find(|a| a["primary"] == true)
        .or(actions.first())?;
    action["id"].as_str().map(str::to_owned)
}

impl Person for Oracle<'_> {
    fn show(&mut self, shown: &Shown<'_>) {
        match shown {
            Shown::Decision {
                id,
                decision,
                recommended,
            } => {
                self.asked.retain(|(open, _, _)| open != id);
                let shown = serde_json::to_string(decision).unwrap_or_default();
                if self.stalled("decision", &decision.id, shown) {
                    return;
                }
                let has = |value: &str| decision.candidates.iter().any(|c| c.value == value);
                let truth = match self.answers {
                    Answers::Truth => self.case.expected(&decision.id),
                    Answers::Recommended => None,
                };
                let (value, by) = match truth {
                    Some(truth) if has(&truth.value) => (truth.value.clone(), "truth"),
                    _ if has(recommended) => ((*recommended).to_owned(), "recommended"),
                    _ => (
                        decision
                            .candidates
                            .first()
                            .map(|c| c.value.clone())
                            .unwrap_or_default(),
                        "first",
                    ),
                };
                self.card("decision", &decision.id, &value, by);
                self.asked.retain(|(open, _, _)| open != id);
                self.asked
                    .push((*id, "choose".into(), json!({"value": value})));
            }
            Shown::Item {
                id,
                layout,
                data,
                waits,
                ..
            } => {
                self.asked.retain(|(open, _, _)| open != id);
                if *waits == Waits::No {
                    return;
                }
                if self.stalled("item", layout, format!("{layout}\u{0}{data}")) {
                    return;
                }
                let answer = match self.answers {
                    Answers::Truth => data["decision"]
                        .as_str()
                        .and_then(|decision| self.case.expected(decision))
                        .map(|truth| (truth.value.clone(), "truth")),
                    Answers::Recommended => self
                        .primary
                        .get(*layout)
                        .map(|action| (action.clone(), "primary")),
                };
                match answer {
                    Some((action, by)) => {
                        self.card("item", layout, &action, by);
                        self.asked.push((*id, action, json!({})));
                    }
                    None => self.card("item", layout, "", "none"),
                }
            }
        }
    }

    fn close(&mut self, id: u32) {
        self.asked.retain(|(open, _, _)| *open != id);
    }

    fn wait(&mut self, open: &[(u32, Open)]) -> Waited {
        let Some(at) = self
            .asked
            .iter()
            .position(|(id, _, _)| open.iter().any(|(open, _)| open == id))
        else {
            return Waited::Gone;
        };
        let (id, action, values) = self.asked.remove(at);
        Waited::Did { id, action, values }
    }
}

/// Model answers kept by request, so a request asked before is not asked
/// again.
pub trait ModelCache {
    fn get(&mut self, key: &str) -> Option<ModelAnswered>;
    fn put(&mut self, key: &str, answered: &ModelAnswered);
}

/// The key of a model request: everything the answer depends on. The same
/// model, system text, prompt, values, context, schema, tools and number
/// of samples give the same key; a change to any of them another.
pub fn request_key(model: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in std::iter::once(&model).chain(parts) {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A [`ModelCache`] in a folder: one file per request, named by its key.
#[derive(Clone, Debug)]
pub struct FolderCache {
    folder: PathBuf,
    /// Requests answered from the folder, and requests that were asked.
    pub hits: u32,
    pub misses: u32,
}

impl FolderCache {
    pub fn new(folder: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(folder)?;
        Ok(Self {
            folder: folder.to_path_buf(),
            hits: 0,
            misses: 0,
        })
    }
}

impl ModelCache for FolderCache {
    fn get(&mut self, key: &str) -> Option<ModelAnswered> {
        let kept = std::fs::read(self.folder.join(format!("{key}.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if kept.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        kept
    }

    fn put(&mut self, key: &str, answered: &ModelAnswered) {
        if let Ok(bytes) = serde_json::to_vec(answered) {
            // A cache that cannot be written only costs a request later.
            let _ = std::fs::write(self.folder.join(format!("{key}.json")), bytes);
        }
    }
}

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values.get(values.len() / 2).copied().unwrap_or(0)
}

fn medians(cases: &[&CaseScore]) -> Medians {
    let of = |f: &dyn Fn(&CaseScore) -> u64| median(cases.iter().map(|c| f(c)).collect());
    Medians {
        requests: u32::try_from(of(&|c| u64::from(c.requests))).unwrap_or(u32::MAX),
        input_tokens: of(&|c| c.input_tokens),
        output_tokens: of(&|c| c.output_tokens),
        seconds: u32::try_from(of(&|c| u64::from(c.seconds))).unwrap_or(u32::MAX),
    }
}

/// What the measured model was declared to be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measured<'a> {
    pub model: &'a str,
    pub context_tokens: u64,
    pub vision: bool,
    /// The corpus's id and digest.
    pub corpus: &'a str,
    /// The day, `YYYY-MM-DD`.
    pub day: &'a str,
}

/// The harness's `results.json` from the scores of a corpus: per decision
/// kind over the `dev` and `held` cases, the totals of both splits, and
/// the medians per case and per path. `train` cases are what a harness is
/// tuned on and count in none of it.
pub fn results(
    bundle: &Bundle,
    harness: &Harness,
    measured: &Measured<'_>,
    cases: &[CaseScore],
) -> Results {
    let judged: Vec<&CaseScore> = cases.iter().filter(|c| c.split != Split::Train).collect();
    let mut kinds: BTreeMap<String, KindScore> = BTreeMap::new();
    for case in &judged {
        for (kind, score) in &case.kinds {
            let total = kinds.entry(kind.clone()).or_default();
            total.right += score.right;
            total.wrong += score.wrong;
            total.person += score.person;
            total.unverified += score.unverified;
            total.requests = total.requests.saturating_add(score.requests);
            total.input_tokens = total.input_tokens.saturating_add(score.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(score.output_tokens);
        }
    }
    let split = |split: Split| {
        let of: Vec<&&CaseScore> = judged.iter().filter(|c| c.split == split).collect();
        SplitScore {
            cases: u32::try_from(of.len()).unwrap_or(u32::MAX),
            right: u32::try_from(of.iter().filter(|c| c.right).count()).unwrap_or(u32::MAX),
        }
    };
    let mut paths: BTreeMap<String, Vec<&CaseScore>> = BTreeMap::new();
    for case in judged.iter().filter(|c| !c.path.is_empty()) {
        paths.entry(case.path.clone()).or_default().push(*case);
    }
    Results {
        format: HARNESS_FORMAT,
        harness: harness.file.name.clone(),
        model: measured.model.to_owned(),
        context_tokens: measured.context_tokens,
        vision: measured.vision,
        harness_digest: harness.digest.clone(),
        module_sha256: bundle.module_sha256().to_owned(),
        corpus: measured.corpus.to_owned(),
        measured: measured.day.to_owned(),
        kinds,
        dev: split(Split::Dev),
        held: split(Split::Held),
        medians: medians(&judged),
        branches: paths
            .into_iter()
            .map(|(path, of)| {
                (
                    path,
                    BranchScore {
                        cases: u32::try_from(of.len()).unwrap_or(u32::MAX),
                        medians: medians(&of),
                    },
                )
            })
            .collect(),
    }
}

/// Write `results` as the `results.json` of the harness in `folder`. It
/// is not part of the harness's digest, so writing it changes nothing it
/// names.
pub fn write_results(folder: &Path, results: &Results) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(results)?;
    text.push('\n');
    std::fs::write(folder.join(RESULTS_FILE), text)
}

/// The corpus's id with the digest of its cases' files: what results name
/// as what they measured on.
pub fn corpus_digest(id: &str, folders: &[PathBuf]) -> std::io::Result<String> {
    let mut sorted: Vec<&PathBuf> = folders.iter().collect();
    sorted.sort();
    let mut hash = Sha256::new();
    for folder in sorted {
        let bytes = std::fs::read(folder.join(CASE_FILE))?;
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{id} sha256:{hex}"))
}

/// The scores as a table: one line per `train` and `dev` case with what
/// went wrong, and totals only for `held`, so nobody tunes on what is held
/// out.
pub fn table(cases: &[CaseScore]) -> String {
    let mut out = String::new();
    for case in cases.iter().filter(|c| c.split != Split::Held) {
        let mut wrong: Vec<String> = case
            .kinds
            .iter()
            .filter(|(_, s)| s.wrong + s.person + s.unverified > 0)
            .map(|(kind, s)| {
                format!(
                    "{kind}: {} wrong, {} with the person, {} unverified",
                    s.wrong, s.person, s.unverified
                )
            })
            .collect();
        wrong.extend(case.missing.iter().map(|m| format!("no decision for {m}")));
        out.push_str(&format!(
            "{:<5} {:<24} {:<8} {:>3} requests  {:>7} reasoning / {:>6} answer chars  {}\n",
            match case.split {
                Split::Train => "train",
                Split::Dev => "dev",
                Split::Held => "held",
            },
            case.case,
            match (case.right, case.ended.as_str()) {
                (true, _) => "right",
                (false, "made") => "wrong",
                (false, ended) => ended,
            },
            case.requests,
            case.reasoning.chars,
            case.reasoning.answer_chars,
            wrong.join("; ")
        ));
    }
    let held: Vec<&CaseScore> = cases.iter().filter(|c| c.split == Split::Held).collect();
    if !held.is_empty() {
        out.push_str(&format!(
            "held  {} of {} cases right\n",
            held.iter().filter(|c| c.right).count(),
            held.len()
        ));
    }
    out
}

/// A corpus to run: a plugin, the model and its settings, and the cases.
pub struct Corpus<'a> {
    pub bundle: &'a Bundle,
    pub config: &'a RunConfig,
    /// The harness the person named for the connection.
    pub named: Option<&'a str>,
    /// The caller's grant; each run's is this held to the plugin's reach.
    pub grant: Grant,
    /// The cases' folders.
    pub cases: &'a [PathBuf],
    /// Where each case's run is kept, in a folder of the case's id, with
    /// its score ([`SCORE_FILE`]); none: nothing is kept.
    pub out: Option<&'a Path>,
    /// The person's measurements log each case's run appends its line to
    /// ([`super::measure::LOG_FILE`]); none: nothing is logged.
    pub log: Option<&'a Path>,
    /// How the bench's person answers the cards.
    pub answers: Answers,
}

/// Run every case of `corpus` on `backend`, each on a session of its own
/// from `fresh`, with the [`Oracle`] as its person, and score it. Stop
/// ends the corpus after the case that is running.
pub fn run_corpus(
    corpus: &Corpus<'_>,
    backend: &mut dyn ModelBackend,
    fresh: &mut dyn FnMut() -> crate::Result<Session>,
    mut cache: Option<&mut (dyn ModelCache + 'static)>,
    cancel: &AtomicBool,
) -> crate::Result<Vec<CaseScore>> {
    let files: Vec<&str> = corpus
        .bundle
        .loaded
        .workflow
        .inputs
        .iter()
        .filter(|(_, input)| input.ty == InputType::Files)
        .map(|(name, _)| name.as_str())
        .collect();
    let mut scores = Vec::new();
    for folder in corpus.cases {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let case = Case::load(folder, &files).map_err(crate::Error::Config)?;
        // Every case is kept, so its measurement is its record's: in the
        // corpus's output, or for the case's run alone.
        let (dir, passing) = match corpus.out {
            Some(out) => (out.join(&case.id), false),
            None => (
                std::env::temp_dir().join(format!(
                    "sparksmith-bench-{}-{}",
                    std::process::id(),
                    scores.len()
                )),
                true,
            ),
        };
        if passing && dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        let keep = Some(dir.clone());
        let mut session = fresh()?;
        set_up(&case, &mut session, &corpus.grant).map_err(crate::Error::Config)?;
        let mut oracle = Oracle::answering(&case, corpus.answers, corpus.bundle);
        let mut config = corpus.config.clone();
        config
            .reasoning_by_prompt
            .extend(case.reasoning.iter().map(|(k, v)| (k.clone(), *v)));
        let outcome = run_plugin(
            PluginRun {
                bundle: corpus.bundle,
                inputs: case.inputs.clone(),
                grant: corpus.grant.clone(),
                config: &config,
                named: corpus.named,
                via: String::new(),
                window: false,
                keep: keep.as_deref(),
                cache: cache.as_deref_mut(),
                log: corpus.log,
                children: &[],
            },
            backend,
            &mut session,
            &mut oracle,
            cancel,
        )?;
        // A run that ended before its first step (its files could not be
        // attached: an image-only datasheet for a model without vision) kept
        // only its run and end rows, or none from an older build: scored as
        // failed with nothing spent, and the corpus goes on.
        let record = match std::fs::read_to_string(dir.join(super::RECORD_FILE)) {
            Ok(text) => text,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(why) => return Err(why.into()),
        };
        let measured = super::measure::measure(
            &super::measure::read_record(&record).map_err(crate::Error::Config)?,
        );
        let mut scored = score(&case, &outcome, &measured);
        scored.cards = oracle.cards;
        if passing {
            std::fs::remove_dir_all(&dir)?;
        } else {
            std::fs::write(dir.join(SCORE_FILE), serde_json::to_vec_pretty(&scored)?)?;
            sparksmith_io::persistence::save_project(
                &dir.join(PROJECT_FILE),
                &session.engine().to_file(),
                None,
            )
            .map_err(|why| crate::Error::Config(format!("the case's project: {why}")))?;
        }
        scores.push(scored);
    }
    Ok(scores)
}
