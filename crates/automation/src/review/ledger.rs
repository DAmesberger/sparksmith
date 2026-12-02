//! `assist.review_report`: the review report of a run, built from its
//! ledger (`docs/design/decision-engine.md` §7.1, step 3). Each value of
//! the report is one decision of the ledger, with the page, the method and
//! the verifiers it was recorded with; nothing is read again and nothing
//! is added. What a person checks first leads both the values and the open
//! questions: what they set themselves, what no verifier bore out, and
//! what the samples did not agree on.
use super::SourceDocument;
use super::{Citation, Confidence, ExtractedValue, MAX_TEXT, MAX_VALUES, ReviewReport};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_generator_abi::step::{self, Decision, Evidence, Source, Status};

/// `assist.review_report` parameters.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewReportParams {
    /// The run's ledger, as a plugin names it: `{"$ref": "ledger:"}`.
    pub ledger: LedgerParam,
    /// The part the report is of: its manufacturer part number.
    pub part: String,
    /// What was built, one paragraph.
    #[serde(default)]
    pub summary: String,
}

/// `assist.review_report` reply.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewReportReply {
    pub report: ReviewReport,
}

/// A run's ledger.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LedgerParam {
    /// The run's decisions, each as the step contract records it.
    pub decisions: Vec<Value>,
}

/// Why a person checks a decision first; the order is theirs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum First {
    /// The person set it.
    Person,
    /// No verifier bore it out, or its evidence changed.
    Unverified,
    /// The model's samples did not agree.
    Disagreed,
    /// Low confidence.
    Low,
}

/// Why `decision` is to be checked first, if it is.
fn first(decision: &Decision) -> Option<First> {
    let answer = decision.answer.as_ref()?;
    if answer.by == "person" {
        return Some(First::Person);
    }
    if matches!(
        decision.status,
        Status::Unverified | Status::Stale | Status::Person
    ) {
        return Some(First::Unverified);
    }
    if let Some((agreeing, samples)) = answer
        .by
        .strip_prefix("vote:")
        .and_then(|tally| tally.split_once('/'))
        && agreeing != samples
    {
        return Some(First::Disagreed);
    }
    (answer.confidence == step::Confidence::Low).then_some(First::Low)
}

/// The page a decision's answer was read from: the evidence of the
/// candidate it took, else of any candidate.
fn cited(decision: &Decision) -> Option<&Evidence> {
    let value = decision.answer.as_ref().map(|a| a.value.as_str());
    let page = |evidence: &&Evidence| evidence.source == Source::Document && evidence.page > 0;
    let taken = decision
        .candidates
        .iter()
        .filter(|c| Some(c.value.as_str()) == value)
        .flat_map(|c| c.evidence.iter())
        .find(page);
    taken.or_else(|| {
        decision
            .candidates
            .iter()
            .flat_map(|c| c.evidence.iter())
            .find(page)
    })
}

/// `text` cut to the report's bound on a character boundary.
fn bounded(text: &str) -> String {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn confidence(decision: &Decision, first: Option<First>) -> Confidence {
    match decision.answer.as_ref().map(|a| a.confidence) {
        _ if matches!(first, Some(First::Unverified)) => Confidence::Low,
        Some(step::Confidence::High) => Confidence::High,
        Some(step::Confidence::Medium) => Confidence::Medium,
        _ => Confidence::Low,
    }
}

/// What a person reads for why a decision comes first.
fn reason(first: First) -> &'static str {
    match first {
        First::Person => "you set this",
        First::Unverified => "no check bore this out",
        First::Disagreed => "the model's samples did not agree",
        First::Low => "low confidence",
    }
}

/// The report of `params.part` from the ledger: one value for each
/// answered decision read off a page, and an open question for each
/// decision a person checks first. A decision that cites no page (a rule's
/// or a check's) is no datasheet value and is not listed.
pub fn report(params: &ReviewReportParams) -> Result<ReviewReport, String> {
    let decisions = params
        .ledger
        .decisions
        .iter()
        .map(|d| serde_json::from_value::<Decision>(d.clone()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the ledger does not read: {e}"))?;
    let mut rows: Vec<(Option<First>, ExtractedValue)> = Vec::new();
    let mut questions: Vec<(First, String)> = Vec::new();
    let mut sources: Vec<SourceDocument> = Vec::new();
    for decision in &decisions {
        let Some(answer) = &decision.answer else {
            continue;
        };
        if decision.status == Status::Open {
            continue;
        }
        let first = first(decision);
        let Some(page) = cited(decision) else {
            continue;
        };
        if !sources.iter().any(|s| s.name == page.reference) {
            sources.push(SourceDocument {
                name: page.reference.clone(),
                title: page.reference.clone(),
                revision: String::new(),
            });
        }
        // A value held behind a handle is shown as the page has it.
        let value = if answer.value.starts_with("blob:") || answer.value.trim().is_empty() {
            page.quote.clone()
        } else {
            answer.value.clone()
        };
        let checks: Vec<String> = answer
            .verified
            .iter()
            .map(|v| format!("{} {}", v.by, if v.ok { "passed" } else { "failed" }))
            .collect();
        let note = format!(
            "decision {}; by {}{}{}",
            decision.id,
            answer.by,
            if checks.is_empty() { "" } else { "; " },
            checks.join(", ")
        );
        if let Some(first) = first {
            questions.push((
                first,
                bounded(&format!(
                    "{} ({}): {} — check it on page {}.",
                    decision.question,
                    reason(first),
                    value,
                    page.page
                )),
            ));
        }
        rows.push((
            first,
            ExtractedValue {
                item: bounded(&decision.question),
                value: bounded(&value),
                source: Citation {
                    document: page.reference.clone(),
                    page: page.page,
                    location: if page.location.trim().is_empty() {
                        format!("page {}", page.page)
                    } else {
                        page.location.clone()
                    },
                },
                confidence: confidence(decision, first),
                note: bounded(&note),
            },
        ));
    }
    if rows.len() > MAX_VALUES {
        return Err(format!(
            "the ledger has {} values read off pages; a report lists at most {MAX_VALUES}",
            rows.len()
        ));
    }
    // What a person checks first leads; the rest keep the ledger's order.
    rows.sort_by_key(|(first, _)| (first.is_none(), *first));
    let ordered: Vec<ExtractedValue> = rows.into_iter().map(|(_, v)| v).collect();
    questions.sort_by_key(|(first, _)| *first);
    let summary = if params.summary.trim().is_empty() {
        format!(
            "{} values from the run's ledger, each with its page, method and checks; {} to check first.",
            ordered.len(),
            questions.len()
        )
    } else {
        params.summary.clone()
    };
    Ok(ReviewReport {
        part: bounded(&params.part),
        summary: bounded(&summary),
        sources,
        values: ordered,
        open_questions: questions.into_iter().map(|(_, q)| q).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decision(
        id: &str,
        value: &str,
        by: &str,
        status: &str,
        confidence: &str,
        page: u32,
    ) -> Value {
        json!({
            "id": id,
            "kind": "pin.table",
            "question": format!("What is {id}?"),
            "candidates": [{"value": value, "title": value, "evidence": [{
                "source": if page > 0 { "document" } else { "rule" },
                "reference": "Example sheet",
                "page": page,
                "location": "pin table",
                "quote": value
            }]}],
            "answer": {"value": value, "by": by, "why": "", "verified": [{"by": "on-page", "ok": true, "note": ""}],
                       "confidence": confidence,
                       "usage": {"requests": 0, "input_tokens": 0, "output_tokens": 0}, "revision": 0},
            "status": status
        })
    }

    fn params(decisions: Vec<Value>) -> ReviewReportParams {
        ReviewReportParams {
            ledger: LedgerParam { decisions },
            part: "EX-1".into(),
            summary: String::new(),
        }
    }

    #[test]
    fn each_value_is_one_decision_with_its_page_and_what_a_person_checks_comes_first()
    -> Result<(), String> {
        let report = report(&params(vec![
            decision("pin/1", "VIN", "model", "settled", "high", 3),
            decision(
                "part/known",
                "no",
                "rule:library-search",
                "settled",
                "high",
                0,
            ),
            decision("pin/2", "EN", "vote:2/3", "settled", "medium", 3),
            decision("pin/3", "GND", "person", "settled", "high", 3),
            decision("pin/4", "OUT", "model", "unverified", "medium", 4),
        ]))?;
        let notes: Vec<&str> = report.values.iter().map(|v| v.note.as_str()).collect();
        assert_eq!(
            notes,
            [
                "decision pin/3; by person; on-page passed",
                "decision pin/4; by model; on-page passed",
                "decision pin/2; by vote:2/3; on-page passed",
                "decision pin/1; by model; on-page passed",
            ]
        );
        assert_eq!(report.open_questions.len(), 3);
        assert!(report.open_questions[0].contains("you set this"));
        assert_eq!(report.sources.len(), 1);
        assert!(
            report.citation_problems().is_empty(),
            "{:?}",
            report.citation_problems()
        );
        Ok(())
    }

    #[test]
    fn a_ledger_that_does_not_read_is_refused() {
        let wrong = report(&params(vec![json!({"id": "x"})]));
        assert!(wrong.is_err());
    }
}
