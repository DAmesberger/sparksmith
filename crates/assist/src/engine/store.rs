//! What the host keeps for a run so the plugin's state stays small
//! (`docs/decision-engine.md`): content under handles, and the ledger of
//! decisions.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_generator_abi::step::{Decision, Status};
use std::collections::BTreeMap;

/// The handle of the run's own ledger, as a `data` request names it.
pub const LEDGER: &str = "ledger:";
const BLOB: &str = "blob:";

/// Content the host keeps under handles: replies, model answers, files
/// read. A handle is text the plugin passes back and never reads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "KeptBlobs")]
pub struct Blobs {
    next: u64,
    held: BTreeMap<String, Value>,
    /// The bytes held, as JSON: counted as each is kept, and again when a
    /// kept run is read back.
    #[serde(skip_serializing)]
    bytes: u64,
}

/// [`Blobs`] as a kept run holds them: its bytes are counted again.
#[derive(Deserialize)]
struct KeptBlobs {
    next: u64,
    held: BTreeMap<String, Value>,
}

impl From<KeptBlobs> for Blobs {
    fn from(kept: KeptBlobs) -> Self {
        let bytes = kept.held.values().map(json_bytes).sum();
        Self {
            next: kept.next,
            held: kept.held,
            bytes,
        }
    }
}

/// The bytes `value` takes as JSON.
fn json_bytes(value: &Value) -> u64 {
    serde_json::to_string(value).map_or(0, |text| text.len() as u64)
}

impl Blobs {
    /// Keep `value`; the handle it is found under.
    pub fn put(&mut self, value: Value) -> String {
        self.next += 1;
        let handle = format!("{BLOB}{}", self.next);
        self.bytes = self.bytes.saturating_add(json_bytes(&value));
        self.held.insert(handle.clone(), value);
        handle
    }

    /// The bytes held, as JSON (the plugin's content limit bounds them,
    /// [`crate::settings::PluginLimits`]).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn get(&self, handle: &str) -> Option<&Value> {
        self.held.get(handle)
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// `value` with every `{"$ref": handle, "at"?: pointer}` object replaced
    /// by what the handle holds (at the pointer): how a call's parameters
    /// name content too large for a request. A handle this run does not
    /// hold is an error naming it. [`LEDGER`] names the run's ledger,
    /// `ledger`, as it stands now.
    pub fn resolve(&self, value: &Value, ledger: &Value) -> Result<Value, String> {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(handle)) = map.get("$ref")
                    && map.keys().all(|key| key == "$ref" || key == "at")
                {
                    let held = (handle == LEDGER)
                        .then_some(ledger)
                        .or_else(|| self.get(handle))
                        .ok_or_else(|| format!("The handle {handle} is not one this run holds."))?;
                    let at = map.get("at").and_then(Value::as_str).unwrap_or("");
                    return super::view::read(held, at)
                        .ok_or_else(|| format!("The handle {handle} holds nothing at {at:?}."));
                }
                map.iter()
                    .map(|(key, value)| Ok((key.clone(), self.resolve(value, ledger)?)))
                    .collect::<Result<serde_json::Map<String, Value>, String>>()
                    .map(Value::Object)
            }
            Value::Array(items) => items
                .iter()
                .map(|item| self.resolve(item, ledger))
                .collect::<Result<Vec<Value>, String>>()
                .map(Value::Array),
            other => Ok(other.clone()),
        }
    }
}

/// The run's decisions, in the order they were first recorded. A decision
/// recorded again replaces the one of its id, in place, with one
/// exception: a settled decision is replaced only by another settled one
/// or by the person's answer, never by a weaker reading of the run (a
/// later chunk, another attempt) ([`Ledger::record`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    decisions: Vec<Decision>,
}

impl Ledger {
    /// Record `decisions`, each replacing the one of its id. Nothing below
    /// settled (open, unverified, waiting) replaces a settled decision;
    /// only another settled one or the person's answer (reopening it, or
    /// answering it anew) does: what a run settled stays settled whatever
    /// a later part of the run records.
    pub fn record(&mut self, decisions: &[Decision]) {
        for decision in decisions {
            match self.decisions.iter_mut().find(|d| d.id == decision.id) {
                Some(held) if !replaces(held, decision) => {}
                Some(held) => *held = decision.clone(),
                None => self.decisions.push(decision.clone()),
            }
        }
    }

    pub fn decisions(&self) -> &[Decision] {
        &self.decisions
    }

    pub fn get(&self, id: &str) -> Option<&Decision> {
        self.decisions.iter().find(|d| d.id == id)
    }

    /// The ledger as a `data` request reads it: `{"decisions": […]}`.
    pub fn value(&self) -> Value {
        json!({"decisions": self.decisions})
    }
}

/// Whether `new` may take the place of `held`: a settled decision only
/// gives way to another settled one or to the person's answer.
fn replaces(held: &Decision, new: &Decision) -> bool {
    let by_person = new.answer.as_ref().is_some_and(|a| a.by == "person");
    held.status != Status::Settled || new.status == Status::Settled || by_person
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_generator_abi::step::Status;

    fn decision(id: &str, status: Status) -> Decision {
        Decision {
            id: id.into(),
            kind: "pin.direction".into(),
            question: "Which way?".into(),
            candidates: Vec::new(),
            answer: None,
            status,
        }
    }

    #[test]
    fn a_handle_names_content_and_a_ref_brings_it_into_parameters() -> Result<(), String> {
        let mut blobs = Blobs::default();
        let document = blobs.put(json!({"format": 1, "rows": [{"number": "1"}, {"number": "2"}]}));
        assert_eq!(document, "blob:1");
        assert_eq!(blobs.put(json!("page text")), "blob:2");
        let params = json!({"target": {"draft": 26},
            "document": {"$ref": "blob:1"},
            "first": {"$ref": "blob:1", "at": "/rows/0"},
            "note": {"$ref": "kept as it is", "other": true}});
        let filled = blobs.resolve(&params, &json!({"decisions": [{"id": "pin/1"}]}))?;
        let ledger = blobs.resolve(
            &json!({"of": {"$ref": LEDGER, "at": "/decisions/0/id"}}),
            &json!({"decisions": [{"id": "pin/1"}]}),
        )?;
        assert_eq!(ledger, json!({"of": "pin/1"}));
        assert_eq!(filled["document"]["rows"][1]["number"], "2");
        assert_eq!(filled["first"], json!({"number": "1"}));
        assert_eq!(filled["target"], json!({"draft": 26}));
        assert_eq!(filled["note"]["other"], true);
        let gone = blobs.resolve(&json!({"document": {"$ref": "blob:9"}}), &Value::Null);
        assert!(gone.is_err_and(|why| why.contains("blob:9")));
        let nowhere = blobs.resolve(&json!({"$ref": "blob:1", "at": "/pins"}), &Value::Null);
        assert!(nowhere.is_err_and(|why| why.contains("/pins")));
        Ok(())
    }

    #[test]
    fn a_settled_decision_gives_way_only_to_a_settled_one_or_the_person() {
        let mut ledger = Ledger::default();
        ledger.record(&[decision("pin/IO60/mode/spi_boot", Status::Settled)]);
        // A later chunk of the run records it open: kept settled.
        ledger.record(&[decision("pin/IO60/mode/spi_boot", Status::Open)]);
        assert_eq!(
            ledger.get("pin/IO60/mode/spi_boot").map(|d| d.status),
            Some(Status::Settled)
        );
        // Nor unverified, nor waiting for the person: a weaker reading of
        // the run never demotes it.
        for weaker in [Status::Unverified, Status::Person] {
            ledger.record(&[decision("pin/IO60/mode/spi_boot", weaker)]);
            assert_eq!(
                ledger.get("pin/IO60/mode/spi_boot").map(|d| d.status),
                Some(Status::Settled),
                "{weaker:?}"
            );
        }
        // Another settled reading replaces it.
        let mut again = decision("pin/IO60/mode/spi_boot", Status::Settled);
        again.question = "Again?".into();
        ledger.record(&[again]);
        assert_eq!(
            ledger
                .get("pin/IO60/mode/spi_boot")
                .map(|d| d.question.as_str()),
            Some("Again?")
        );
        // The person reopens a settled one: their answer, open.
        ledger.record(&[decision("pins/table", Status::Settled)]);
        let mut reopened = decision("pins/table", Status::Open);
        reopened.answer = Some(sparksmith_generator_abi::step::Answer {
            value: String::new(),
            by: "person".into(),
            why: "Reopened.".into(),
            verified: Vec::new(),
            confidence: sparksmith_generator_abi::step::Confidence::Low,
            usage: sparksmith_generator_abi::step::Usage::default(),
            revision: 0,
        });
        ledger.record(&[reopened]);
        assert_eq!(
            ledger.get("pins/table").map(|d| d.status),
            Some(Status::Open)
        );
    }

    #[test]
    fn the_ledger_keeps_each_decision_once_in_the_order_it_came() {
        let mut ledger = Ledger::default();
        ledger.record(&[
            decision("pins/table", Status::Open),
            decision("package/generator", Status::Person),
        ]);
        ledger.record(&[decision("pins/table", Status::Person)]);
        let ids: Vec<&str> = ledger.decisions().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["pins/table", "package/generator"]);
        assert_eq!(
            ledger.get("pins/table").map(|d| d.status),
            Some(Status::Person)
        );
        assert_eq!(ledger.value()["decisions"][1]["id"], "package/generator");
    }
}
