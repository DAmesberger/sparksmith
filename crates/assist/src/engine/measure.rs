//! Every run is a measurement (`docs/design/decision-engine.md`, "Tuning
//! and testing"): what it spent and how each decision came out, derived by
//! one pure function, [`measure`], from the run's record
//! ([`super::RECORD_FILE`]) and nothing else. The host writes the result as
//! [`MEASURE_FILE`] beside the record and appends a [`LogLine`] of hashes
//! and figures to the person's measurements log; the bench reads the same
//! function.
//!
//! **The record** is one file of rows, each named by its `record` field:
//! one `run` row (the arm: the plugin, its bundle, module and harness by
//! hash, the model and its declared capabilities), the `step` rows
//! ([`StepRow`]) and a `model` row for every model request answered
//! ([`ModelRow`]: the request, the full answers, what each sample cost, the
//! time it took and each sample's conversation), and the `end` row once the
//! run stops ([`EndRow`]: how it ended and who ended it, in their words).
//!
//! **Tokens per decision add up.** Every model answer's usage goes, whole,
//! to the next `record` request the plugin makes that names a decision
//! answered by the model (`by` is `model`, `vote` or `vote:…`): split evenly over
//! those decisions, input and output tokens apart, the remainder of each
//! division on the first of them in record order. Answers asked before
//! such a record wait for it, together. What no such record follows is
//! `shared`. So the decisions' tokens and `shared` sum exactly to the run's
//! totals, and nothing is counted twice. A figure a plugin writes into an
//! answer's own `usage` (the vote's tally) is kept as `stated`, beside the
//! attributed tokens, and is never added to any sum.
//!
//! **Cached answers are reused, not spent.** An answer the model-answer
//! cache gave (the bench's) was not sent: its model row says `cached`, its
//! time is 0, and its usage (what the first answer cost) goes to `reused`,
//! by the same rule and apart from the spent tokens, so `totals` is what
//! the run spent.
//!
//! **Changed by the person** counts a decision the person answered with
//! another value than the model's or a rule's last answer to it; the same
//! value is `confirmed`.
use super::run::StepRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_generator_abi::step::{Decision, Event, Refusal, Request, Status, Usage};
use std::collections::BTreeMap;

/// The measurement beside a run's record.
pub const MEASURE_FILE: &str = "measure.json";
/// The person's measurements log, in their data folder beside `runs/`.
pub const LOG_FILE: &str = "measurements.jsonl";

/// The arm a run measures: what ran, by hash, on which model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    /// Always `run`.
    pub record: String,
    pub plugin: String,
    pub version: String,
    /// The bundle's digest, its module's and its harness's.
    pub bundle: String,
    pub module_sha256: String,
    pub harness: String,
    pub harness_digest: String,
    pub model: String,
    /// The connection's declared capabilities, as the run's facts say them.
    pub capabilities: String,
    /// The connection's default reasoning level, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<crate::model::reasoning::Reasoning>,
    /// The fields the connection's reasoning control sends at its default level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_sent: Option<Value>,
}

/// One model request and what it answered.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    /// Always `model`.
    pub record: String,
    /// The steps the record held when it was asked: its place among them.
    pub after: u64,
    pub id: u32,
    pub prompt: String,
    pub schema: String,
    /// Samples asked.
    pub samples: u32,
    /// What the prompt's placeholders took, and the SHA-256 of each piece
    /// of context the model read: the full prompt can be made again from
    /// the harness.
    pub values: Value,
    pub context_sha256: Vec<String>,
    /// Every answer whole, and where the others broke.
    pub answers: Vec<Value>,
    pub refusals: Vec<Refusal>,
    pub usage: Usage,
    /// What each sample cost, in the order asked; empty from a host that
    /// does not count them apart.
    #[serde(default)]
    pub sample_usage: Vec<Usage>,
    /// Of its output, the reasoning and the answer.
    #[serde(default)]
    pub reasoning: super::drive::Reasoning,
    /// Wall time of the request, milliseconds; 0 for a cached answer.
    pub ms: f64,
    /// Answered from the model-answer cache: nothing was sent, and its
    /// usage is what the first answer cost.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// Characters sent beside the system text: the filled prompt and the
    /// context (0 in records made before it was kept).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub sent_chars: u64,
    /// Each sample's conversation: its requests with why each stopped and
    /// its tokens, the calls refused in it, its condensings and why it
    /// ended (empty in records made before they were kept).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<super::drive::Turn>,
    /// The reasoning level resolved for this model request, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<crate::model::reasoning::Reasoning>,
    /// The wire fields the connection's reasoning control added to the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_sent: Option<Value>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// How the run ended, the record's last row: written once the run stops,
/// whoever stopped it, so a run the host ended (a broken rule, a limit, a
/// document that could not be attached) says why.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EndRow {
    /// Always `end`.
    pub record: String,
    /// `made`, `partial`, `cancelled` or `failed` as the plugin ended it,
    /// `failed` when the host ended it, `waiting` when it waits for a
    /// person nobody is.
    pub outcome: String,
    /// `plugin` (its `done`), `host` (a rule, a bound or a limit) or
    /// `waiting`.
    pub by: String,
    /// The plugin's summary, or the host's reason in its words.
    pub why: String,
    pub steps: u64,
    /// Wall time of the whole run, seconds.
    pub seconds: f64,
    /// Every model request's tokens, cache written and read apart.
    pub usage: crate::usage::Usage,
    pub requests: u32,
    /// What the run's facts warn of (a prompt the server may have cut).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A run's record, read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub run: Option<RunRow>,
    pub steps: Vec<StepRow>,
    pub models: Vec<ModelRow>,
    pub end: Option<EndRow>,
}

/// Read a record's rows. A row of a kind this build does not know is
/// refused, naming it.
pub fn read_record(text: &str) -> Result<Record, String> {
    let mut record = Record::default();
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("record line {}: {e}", n + 1))?;
        let at = |e: serde_json::Error| format!("record line {}: {e}", n + 1);
        match value.get("record").and_then(Value::as_str) {
            Some("step") => record
                .steps
                .push(serde_json::from_value(value).map_err(at)?),
            Some("model") => record
                .models
                .push(serde_json::from_value(value).map_err(at)?),
            Some("run") => record.run = Some(serde_json::from_value(value).map_err(at)?),
            Some("end") => record.end = Some(serde_json::from_value(value).map_err(at)?),
            other => {
                return Err(format!(
                    "record line {}: a row of kind {other:?}, which this build does not read",
                    n + 1
                ));
            }
        }
    }
    Ok(record)
}

/// Requests and tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spent {
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Spent {
    fn add(&mut self, other: Spent) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

impl From<Usage> for Spent {
    fn from(u: Usage) -> Self {
        Self {
            requests: u.requests,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
        }
    }
}

/// One model request, measured.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestMeasure {
    pub id: u32,
    pub prompt: String,
    pub schema: String,
    pub samples: u32,
    /// What it cost; for a cached answer, nothing: its usage is `reused`.
    pub spent: Spent,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reused: Spent,
    pub cached: bool,
    pub sample_spent: Vec<Spent>,
    /// Samples that gave no fitting answer.
    pub refused: u32,
    pub ms: f64,
    /// Of its output, the reasoning and the answer; nothing for a cached
    /// answer, which was not sent.
    #[serde(default)]
    pub reasoning: super::drive::Reasoning,
    /// The decisions its tokens went to; empty when they are `shared`.
    pub decisions: Vec<String>,
}

/// One decision, as the run left it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionMeasure {
    pub id: String,
    pub kind: String,
    pub status: String,
    /// The method of its last answer (`model`, `rule:…`, `person`, …).
    pub by: String,
    pub verifiers_passed: u32,
    pub verifiers_refused: u32,
    /// The person answered it.
    pub person: bool,
    /// The person replaced the model's or a rule's answer with another
    /// value; `confirmed`, with the same one.
    pub changed: bool,
    pub confirmed: bool,
    /// The model tokens attributed to it, and the cached answers' tokens
    /// attributed by the same rule.
    pub spent: Spent,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reused: Spent,
    /// What the plugin wrote into the answer's own usage; never summed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stated: Spent,
}

fn is_zero(s: &Spent) -> bool {
    *s == Spent::default()
}

/// One decision kind's counts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindMeasure {
    pub decisions: u32,
    pub settled: u32,
    pub unverified: u32,
    pub open: u32,
    pub person: u32,
    pub changed: u32,
    pub confirmed: u32,
    pub verifiers_passed: u32,
    pub verifiers_refused: u32,
    pub spent: Spent,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reused: Spent,
}

/// A run, measured.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Measure {
    pub run: RunRow,
    pub steps: u64,
    /// Every model request's usage that was sent, summed: what the run
    /// spent.
    pub totals: Spent,
    /// Of the sent requests' output, the reasoning and the answer, summed.
    #[serde(default)]
    pub reasoning: super::drive::Reasoning,
    /// The cached answers' usage, summed: what they first cost, reused here
    /// and never spent.
    #[serde(default)]
    pub reused: Spent,
    pub model_ms: f64,
    pub step_ms: f64,
    pub fuel: u64,
    /// Tokens no decision took (answers no model-answered record followed),
    /// spent and reused.
    pub shared: Spent,
    #[serde(default)]
    pub shared_reused: Spent,
    pub requests: Vec<RequestMeasure>,
    pub decisions: Vec<DecisionMeasure>,
    pub kinds: BTreeMap<String, KindMeasure>,
    /// How the run ended (`made`, `partial`, …), and the path its result
    /// names, when it names one.
    pub outcome: String,
    pub path: String,
    /// What could have been carried out at once: steps that asked for
    /// several answers together, and model requests of several samples.
    pub groups: Groups,
}

/// The run's requests that a host could carry out at once (the host does
/// them one after the other): what the measurement of that choice reads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Groups {
    /// Steps whose requests hold two or more calls, data reads or model
    /// requests, and how many such requests they hold.
    pub steps: u32,
    pub requests: u32,
    /// The most such requests one step held.
    pub largest: u32,
    /// Model requests of two or more samples, and their samples.
    pub sampled: u32,
    pub samples: u32,
    /// Wall time of the model requests in those steps and of the sampled
    /// ones, milliseconds: the most at once could save.
    pub model_ms: f64,
}

fn answered_by_model(decision: &Decision) -> bool {
    decision
        .answer
        .as_ref()
        .is_some_and(|a| a.by == "model" || a.by == "vote" || a.by.starts_with("vote:"))
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Open => "open",
        Status::Settled => "settled",
        Status::Person => "person",
        Status::Unverified => "unverified",
        Status::Stale => "stale",
    }
}

/// Split `spent` over `n` shares: each its even part, the remainder of
/// each division on the first.
fn split(spent: Spent, n: usize) -> Vec<Spent> {
    let n64 = n.max(1) as u64;
    let n32 = u32::try_from(n.max(1)).unwrap_or(u32::MAX);
    (0..n.max(1))
        .map(|k| {
            let first = k == 0;
            let part = |total: u64| total / n64 + if first { total % n64 } else { 0 };
            Spent {
                requests: spent.requests / n32 + if first { spent.requests % n32 } else { 0 },
                input_tokens: part(spent.input_tokens),
                output_tokens: part(spent.output_tokens),
            }
        })
        .collect()
}

/// The run's measurement, from its record alone.
pub fn measure(record: &Record) -> Measure {
    let mut out = Measure {
        run: record.run.clone().unwrap_or_default(),
        steps: record.steps.len() as u64,
        ..Measure::default()
    };
    // The model rows, each taken by the first model event of its id after
    // it was asked.
    let mut rows: Vec<Option<&ModelRow>> = record.models.iter().map(Some).collect();
    for row in &record.models {
        out.model_ms += row.ms;
    }
    // The model requests in the order they were answered; `pending` holds
    // indexes into it.
    let mut asked: Vec<RequestMeasure> = Vec::new();
    let mut decisions: Vec<DecisionMeasure> = Vec::new();
    let mut last_value: BTreeMap<String, (String, String)> = BTreeMap::new();
    // Answers whose tokens wait for a record of model-answered decisions.
    let mut pending: Vec<usize> = Vec::new();
    for step in &record.steps {
        out.step_ms += step.ms;
        out.fuel = out.fuel.saturating_add(step.fuel);
        if let Event::Model {
            id,
            usage,
            refusals,
            ..
        } = &step.event
        {
            // The event's usage is what the plugin was told; the model row
            // says what the request was, and whether it was sent at all.
            let row = rows
                .iter_mut()
                .find(|r| r.is_some_and(|r| r.id == *id))
                .and_then(Option::take);
            let cached = row.is_some_and(|r| r.cached);
            let (spent, reused) = if cached {
                (Spent::default(), Spent::from(*usage))
            } else {
                (Spent::from(*usage), Spent::default())
            };
            out.totals.add(spent);
            out.reused.add(reused);
            let reasoning = row
                .filter(|r| !r.cached)
                .map(|r| r.reasoning)
                .unwrap_or_default();
            out.reasoning.add(reasoning);
            asked.push(RequestMeasure {
                id: *id,
                prompt: row.map(|r| r.prompt.clone()).unwrap_or_default(),
                schema: row.map(|r| r.schema.clone()).unwrap_or_default(),
                samples: row.map_or(0, |r| r.samples),
                spent,
                reused,
                cached,
                sample_spent: row
                    .map(|r| r.sample_usage.iter().copied().map(Spent::from).collect())
                    .unwrap_or_default(),
                refused: u32::try_from(refusals.len()).unwrap_or(u32::MAX),
                ms: row.map_or(0.0, |r| r.ms),
                decisions: Vec::new(),
                reasoning,
            });
            pending.push(asked.len() - 1);
        }
        for request in &step.requests {
            match request {
                Request::Record {
                    decisions: recorded,
                } => {
                    let takers: Vec<&Decision> =
                        recorded.iter().filter(|d| answered_by_model(d)).collect();
                    let mut given: BTreeMap<String, (Spent, Spent)> = BTreeMap::new();
                    if !takers.is_empty() && !pending.is_empty() {
                        for at in std::mem::take(&mut pending) {
                            let Some(request) = asked.get_mut(at) else {
                                continue;
                            };
                            let spent = split(request.spent, takers.len());
                            let reused = split(request.reused, takers.len());
                            for ((decision, part), again) in takers.iter().zip(spent).zip(reused) {
                                let entry = given.entry(decision.id.clone()).or_default();
                                entry.0.add(part);
                                entry.1.add(again);
                                request.decisions.push(decision.id.clone());
                            }
                        }
                    }
                    for decision in recorded {
                        let at = match decisions.iter().position(|d| d.id == decision.id) {
                            Some(at) => at,
                            None => {
                                decisions.push(DecisionMeasure {
                                    id: decision.id.clone(),
                                    ..DecisionMeasure::default()
                                });
                                decisions.len() - 1
                            }
                        };
                        let entry = &mut decisions[at];
                        entry.kind = decision.kind.clone();
                        entry.status = status_name(decision.status).to_owned();
                        if let Some((part, again)) = given.get(&decision.id) {
                            entry.spent.add(*part);
                            entry.reused.add(*again);
                        }
                        if let Some(answer) = &decision.answer {
                            entry.by = answer.by.clone();
                            entry.verifiers_passed =
                                answer.verified.iter().filter(|v| v.ok).count() as u32;
                            entry.verifiers_refused =
                                answer.verified.iter().filter(|v| !v.ok).count() as u32;
                            entry.stated = Spent::from(answer.usage);
                            if answer.by == "person" {
                                entry.person = true;
                                match last_value.get(&decision.id) {
                                    Some((by, value)) if by != "person" => {
                                        if *value == answer.value {
                                            entry.confirmed = true;
                                        } else {
                                            entry.changed = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            last_value.insert(
                                decision.id.clone(),
                                (answer.by.clone(), answer.value.clone()),
                            );
                        }
                    }
                }
                Request::Done {
                    outcome, result, ..
                } => {
                    out.outcome = serde_json::to_value(outcome)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    out.path = serde_json::from_str::<Value>(result)
                        .ok()
                        .and_then(|r| r.get("path").and_then(Value::as_str).map(str::to_owned))
                        .unwrap_or_default();
                }
                _ => {}
            }
        }
    }
    for at in pending {
        if let Some(request) = asked.get(at) {
            out.shared.add(request.spent);
            out.shared_reused.add(request.reused);
        }
    }
    for decision in &decisions {
        let kind = out.kinds.entry(decision.kind.clone()).or_default();
        kind.decisions += 1;
        match decision.status.as_str() {
            "settled" => kind.settled += 1,
            "unverified" => kind.unverified += 1,
            "open" | "stale" => kind.open += 1,
            _ => {}
        }
        kind.person += u32::from(decision.person);
        kind.changed += u32::from(decision.changed);
        kind.confirmed += u32::from(decision.confirmed);
        kind.verifiers_passed += decision.verifiers_passed;
        kind.verifiers_refused += decision.verifiers_refused;
        kind.spent.add(decision.spent);
        kind.reused.add(decision.reused);
    }
    // What a host could have done at once.
    for step in &record.steps {
        let answered: Vec<&Request> = step
            .requests
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Request::Call { .. } | Request::Data { .. } | Request::Model { .. }
                )
            })
            .collect();
        if answered.len() >= 2 {
            out.groups.steps += 1;
            out.groups.requests += answered.len() as u32;
            out.groups.largest = out.groups.largest.max(answered.len() as u32);
            for request in &answered {
                if let Request::Model { id, .. } = request {
                    out.groups.model_ms += asked.iter().find(|a| a.id == *id).map_or(0.0, |a| a.ms);
                }
            }
        }
    }
    for request in &asked {
        if request.samples >= 2 {
            out.groups.sampled += 1;
            out.groups.samples += request.samples;
            out.groups.model_ms += request.ms;
        }
    }
    // A run the host ended has no `done`: its end row says how it ended.
    if out.outcome.is_empty()
        && let Some(end) = &record.end
    {
        out.outcome = end.outcome.clone();
    }
    out.requests = asked;
    out.decisions = decisions;
    out
}

/// One line of the person's measurements log: hashes and figures, never a
/// prompt's text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LogLine {
    pub plugin: String,
    pub version: String,
    pub bundle: String,
    pub module_sha256: String,
    pub harness: String,
    pub harness_digest: String,
    pub model: String,
    pub capabilities: String,
    /// The connection's default reasoning level, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<crate::model::reasoning::Reasoning>,
    /// The fields the connection's reasoning control sends at its default level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_sent: Option<Value>,
    /// The day the run ended, `YYYY-MM-DD`.
    pub day: String,
    pub outcome: String,
    pub path: String,
    pub steps: u64,
    pub totals: Spent,
    pub reused: Spent,
    pub shared: Spent,
    pub model_ms: f64,
    pub kinds: BTreeMap<String, KindMeasure>,
}

impl LogLine {
    pub fn of(measure: &Measure, day: &str) -> Self {
        let run = &measure.run;
        Self {
            plugin: run.plugin.clone(),
            version: run.version.clone(),
            bundle: run.bundle.clone(),
            module_sha256: run.module_sha256.clone(),
            harness: run.harness.clone(),
            harness_digest: run.harness_digest.clone(),
            model: run.model.clone(),
            capabilities: run.capabilities.clone(),
            reasoning: run.reasoning,
            reasoning_sent: run.reasoning_sent.clone(),
            day: day.to_owned(),
            outcome: measure.outcome.clone(),
            path: measure.path.clone(),
            steps: measure.steps,
            totals: measure.totals,
            reused: measure.reused,
            shared: measure.shared,
            model_ms: measure.model_ms,
            kinds: measure.kinds.clone(),
        }
    }
}

/// The day as `YYYY-MM-DD` (UTC), from days since 1970-01-01.
pub fn day(days: u64) -> String {
    // Civil date from a day count (the proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn today() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    day(seconds / 86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_count_is_its_civil_date() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(59), "1970-03-01");
        assert_eq!(day(11_016), "2000-02-29");
        assert_eq!(day(20_783), "2026-11-26");
    }
    use sparksmith_generator_abi::step::{Answer, Confidence, Usage};

    fn answered(id: &str, by: &str, value: &str) -> Decision {
        Decision {
            id: id.into(),
            kind: "pin".into(),
            question: String::new(),
            candidates: Vec::new(),
            answer: Some(Answer {
                value: value.into(),
                by: by.into(),
                why: String::new(),
                verified: Vec::new(),
                confidence: Confidence::Medium,
                usage: Usage::default(),
                revision: 0,
            }),
            status: Status::Settled,
        }
    }

    fn step(n: u64, event: Event, decisions: Vec<Decision>) -> StepRow {
        StepRow {
            record: "step".into(),
            n,
            event,
            state_sha256: String::new(),
            state_bytes: 0,
            requests: vec![Request::Record { decisions }],
            fuel: 0,
            ms: 0.0,
        }
    }

    fn model_event(id: u32, input: u64, output: u64) -> Event {
        Event::Model {
            id,
            answers: Vec::new(),
            handles: Vec::new(),
            refusals: Vec::new(),
            usage: Usage {
                requests: 1,
                input_tokens: input,
                output_tokens: output,
            },
            samples: Vec::new(),
        }
    }

    /// A person who answers with another value changed the model's answer;
    /// one who gives the same value confirmed it; neither is both.
    #[test]
    fn a_replaced_value_is_changed_and_the_same_value_confirmed() {
        let record = Record {
            run: None,
            steps: vec![
                step(
                    1,
                    model_event(1, 10, 3),
                    vec![answered("a", "model", "in"), answered("b", "model", "out")],
                ),
                step(
                    2,
                    Event::Resume,
                    vec![
                        answered("a", "person", "out"),
                        answered("b", "person", "out"),
                    ],
                ),
            ],
            models: Vec::new(),
            end: None,
        };
        let measured = measure(&record);
        let of = |id: &str| measured.decisions.iter().find(|d| d.id == id).cloned();
        let (a, b) = (of("a").unwrap_or_default(), of("b").unwrap_or_default());
        assert!(a.changed && !a.confirmed && a.person);
        assert!(b.confirmed && !b.changed && b.person);
        let kind = &measured.kinds["pin"];
        assert_eq!((kind.changed, kind.confirmed, kind.person), (1, 1, 2));
    }

    /// A cached answer was not sent: its tokens are reused, attributed by
    /// the same rule, and the run spent none of them.
    #[test]
    fn a_cached_answer_is_reused_and_not_spent() {
        let record = Record {
            run: None,
            steps: vec![
                step(1, model_event(1, 9, 4), vec![answered("x", "model", "1")]),
                step(2, model_event(2, 5, 1), vec![answered("y", "model", "2")]),
            ],
            models: vec![ModelRow {
                record: "model".into(),
                id: 1,
                cached: true,
                ..ModelRow::default()
            }],
            end: None,
        };
        let measured = measure(&record);
        let six = |requests, input_tokens, output_tokens| Spent {
            requests,
            input_tokens,
            output_tokens,
        };
        assert_eq!(measured.totals, six(1, 5, 1));
        assert_eq!(measured.reused, six(1, 9, 4));
        let x = &measured.decisions[0];
        assert_eq!((x.spent, x.reused), (Spent::default(), six(1, 9, 4)));
        assert!(measured.requests[0].cached);
    }

    /// One answer that feeds three decisions is split evenly, the
    /// remainder on the first; an answer no model-answered record follows
    /// is shared; together they are the totals.
    #[test]
    fn tokens_split_evenly_and_add_up_to_the_totals() {
        let record = Record {
            run: None,
            steps: vec![
                step(
                    1,
                    model_event(1, 10, 5),
                    vec![
                        answered("x", "model", "1"),
                        answered("y", "model", "2"),
                        answered("z", "rule:map", "3"),
                        answered("w", "vote", "4"),
                    ],
                ),
                step(
                    2,
                    model_event(2, 7, 2),
                    vec![answered("r", "rule:map", "5")],
                ),
            ],
            models: Vec::new(),
            end: None,
        };
        let measured = measure(&record);
        let spent = |id: &str| {
            measured
                .decisions
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.spent)
                .unwrap_or_default()
        };
        // 10 and 5 over x, y and w: 4/3/3 and 3/1/1, a request on x.
        assert_eq!(
            spent("x"),
            Spent {
                requests: 1,
                input_tokens: 4,
                output_tokens: 3
            }
        );
        assert_eq!(
            spent("y"),
            Spent {
                requests: 0,
                input_tokens: 3,
                output_tokens: 1
            }
        );
        assert_eq!(spent("z"), Spent::default(), "a rule's answer takes none");
        assert_eq!(spent("w").input_tokens, 3);
        // The second answer was followed by no model-answered record.
        assert_eq!(
            measured.shared,
            Spent {
                requests: 1,
                input_tokens: 7,
                output_tokens: 2
            }
        );
        let mut summed = measured.shared;
        for d in &measured.decisions {
            summed.add(d.spent);
        }
        assert_eq!(summed, measured.totals);
    }
}
