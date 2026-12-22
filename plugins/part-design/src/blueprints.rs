//! A reviewed reference circuit is a companion to a part. Its topology can
//! travel in the run result even in an empty project. Only a separate,
//! explicit choice may attach it to a schematic block.
use crate::{Phase, State, answer, ask, decision, decoded, json, pins, text_map, verified};
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Candidate, Confidence, Decision, Evidence, PLACE_CHAT, Refusal, Request, Source, Status, Waits,
};

const KIND: &str = "reference.circuit";
const ID: &str = "reference/circuit";
const FORM: &str = "reference-circuit";
const KEEP: &str = "keep";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
pub struct Work {
    text: String,
    image: String,
    quote: String,
    blueprint: Option<Blueprint>,
    missing: BTreeSet<String>,
    from: u32,
    target: u64,
    revision: u64,
    reviewed: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    visual_only: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    actor: String,
}

impl Work {
    pub fn result(&self) -> Option<&Blueprint> {
        self.blueprint.as_ref().filter(|_| self.reviewed)
    }
}

/// The declarative, connectivity-only subset of the native BlockBlueprint.
/// Deliberately exclude executable rules, physical layout and routing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
pub struct Blueprint {
    source: String,
    anchor_slot: String,
    slots: Vec<Slot>,
    topology: Vec<Edge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
struct Slot {
    name: String,
    role: String,
    #[serde(default)]
    optional: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    package_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mpn_prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
struct Edge {
    from_slot: String,
    from_pin: String,
    to_slot: String,
    to_pin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    net_tag: Option<String>,
}

#[derive(Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
struct Circuit {
    quote: String,
    anchor_slot: String,
    slots: Vec<Slot>,
    topology: Vec<Edge>,
}

fn label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.trim() == s && !s.chars().any(char::is_control)
}

impl Blueprint {
    /// Before it can be offered independently of a project, check that the
    /// model supplied a single graph with named, verifiable device pins.
    fn device_pins(&self) -> Result<BTreeSet<String>, &'static str> {
        if self.slots.len() < 2 || self.topology.is_empty() || json(self).len() > 4096 {
            return Err("The reference circuit is empty or outside the review size limit.");
        }
        let mut names = BTreeSet::new();
        for s in &self.slots {
            if !label(&s.name)
                || !names.insert(&s.name)
                || !matches!(
                    s.role.as_str(),
                    "ic" | "resistor"
                        | "capacitor"
                        | "inductor"
                        | "diode"
                        | "transistor"
                        | "crystal"
                        | "connector"
                        | "any"
                )
                || s.mpn_prefix.is_some()
                || s.package_hint.as_ref().is_some_and(|p| !label(p))
                || (s.name == self.anchor_slot && s.optional)
            {
                return Err("One or more circuit slots are ambiguous.");
            }
        }
        let mut pins = BTreeSet::new();
        let mut joined = BTreeSet::from([&self.anchor_slot]);
        for e in &self.topology {
            if e.from_slot == e.to_slot || e.net_tag.as_ref().is_some_and(|n| !label(n)) {
                return Err("Invalid reference circuit connection.");
            }
            for (name, pin) in [(&e.from_slot, &e.from_pin), (&e.to_slot, &e.to_pin)] {
                let slot = self
                    .slots
                    .iter()
                    .find(|s| s.name == *name)
                    .ok_or("Unknown circuit slot.")?;
                if !label(pin)
                    || (pin == "*"
                        && (name == &self.anchor_slot
                            || !matches!(
                                slot.role.as_str(),
                                "resistor" | "capacitor" | "inductor"
                            )))
                {
                    return Err("A circuit terminal needs a specific pin name.");
                }
                if name == &self.anchor_slot {
                    pins.insert(pin.clone());
                }
            }
        }
        loop {
            let count = joined.len();
            for e in &self.topology {
                if joined.contains(&e.from_slot) || joined.contains(&e.to_slot) {
                    joined.extend([&e.from_slot, &e.to_slot]);
                }
            }
            if joined.len() == count {
                break;
            }
        }
        if joined != names || pins.is_empty() {
            return Err("The reference circuit has disconnected slots or no device.");
        }
        Ok(pins)
    }
}

pub fn start(state: &mut State) -> Vec<Request> {
    if state.pages.reference_circuit == 0 {
        return crate::publish::start(state);
    }
    state.blueprint = Work::default();
    ask(state, "blueprint-read", Phase::Publish)
}

pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let w = &state.blueprint;
    let page = state.pages.reference_circuit;
    let call = |entry: &str, params, want| Request::Call {
        id,
        entry: entry.into(),
        params,
        want,
        dry_run: false,
    };
    Some(match what {
        "blueprint-read" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", page.to_string()),
            ]),
            Vec::new(),
        ),
        "blueprint-image" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Image<'a> {
                document: &'a str,
                page: u32,
            }
            call(
                "assist.document_page",
                json(&Image {
                    document: &state.pages.document,
                    page,
                }),
                Vec::new(),
            )
        }
        "blueprint-extract" => Request::Model {
            id,
            prompt: FORM.into(),
            schema: FORM.into(),
            samples: 1,
            tools: Vec::new(),
            values: text_map(&[("part", state.part.clone()), ("page", page.to_string())]),
            context: [w.text.clone(), w.image.clone()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
        },
        "blueprint-cite" => Request::Data {
            id,
            file: w.text.clone(),
            want: vec!["/text".into()],
        },
        "blueprint-pins" => {
            let (from, to) = pins::span_of(w.from, pins::CHUNK, state.terminals);
            pins::rows_call(state, id, from, to)
        }
        "blueprint-review" => Request::Item {
            id,
            layout: FORM.into(),
            data: card(state, w.blueprint.as_ref()?),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "blueprint-list" => call("block.list", "{}".into(), vec!["/result".into()]),
        "blueprint-target" => Request::Decide {
            id,
            decision: state.asking.clone()?,
            recommended: KEEP.into(),
        },
        "blueprint-set" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Set<'a> {
                expected_revision: u64,
                id: u64,
                blueprint: &'a Blueprint,
            }
            call(
                "block.set_blueprint",
                json(&Set {
                    expected_revision: w.revision,
                    id: w.target,
                    blueprint: w.result()?,
                }),
                Vec::new(),
            )
        }
        _ => return None,
    })
}

pub fn modelled(state: &mut State, answers: &[String], said: String) -> Vec<Request> {
    let Some(c) = answers
        .first()
        .and_then(|s| decoded::<Circuit>(s, FORM).ok())
    else {
        return finish(
            state,
            &format!("Could not read the reference circuit. {said}"),
        );
    };
    if c.quote.trim().is_empty() || c.quote.len() > 256 {
        return finish(state, "No identifiable reference circuit caption.");
    }
    let bp = Blueprint {
        source: format!(
            "{} · {} p. {} · {}",
            state.part, state.pages.document, state.pages.reference_circuit, c.quote
        ),
        anchor_slot: c.anchor_slot,
        slots: c.slots,
        topology: c.topology,
    };
    let pins = match bp.device_pins() {
        Ok(pins) => pins,
        Err(why) => return finish(state, why),
    };
    let w = &mut state.blueprint;
    w.quote = c.quote;
    w.blueprint = Some(bp);
    w.missing = pins;
    w.from = 1;
    ask(state, "blueprint-cite", Phase::Publish)
}

pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
    cut: bool,
) -> Vec<Request> {
    if let Some(reason) = refusal
        && what != "blueprint-image"
    {
        return finish(state, &reason.message);
    }
    if cut {
        return finish(state, "Incomplete reply during circuit verification.");
    }
    match what {
        "blueprint-read" => {
            state.blueprint.text = handle;
            ask(state, "blueprint-image", Phase::Publish)
        }
        "blueprint-image" => {
            if refusal.is_none() {
                state.blueprint.image = handle;
            }
            ask(state, "blueprint-extract", Phase::Publish)
        }
        "blueprint-cite" => {
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Page {
                #[serde(rename = "/text")]
                text: String,
            }
            let Ok(page) = decoded::<Page>(view, FORM) else {
                return finish(state, "Cannot read the reference circuit page.");
            };
            let caption_found = crate::modes::stated(&page.text, &state.blueprint.quote);
            let visual_only = !caption_found
                && !state.blueprint.image.is_empty()
                && (!crate::searchable(&page.text) || crate::non_marker_chars(&page.text) < 320);
            if !caption_found && !visual_only {
                return finish(state, "Could not verify the circuit caption on its page.");
            }
            state.blueprint.visual_only = visual_only;
            if visual_only {
                state.flag(
                    "blueprint.visual_only",
                    None,
                    format!(
                        "Page {} has no searchable circuit text; verify the reference circuit visually.",
                        state.pages.reference_circuit
                    ),
                );
            }
            if let Some(bp) = &mut state.blueprint.blueprint {
                let number = crate::part_number(&state.part);
                for slot in &mut bp.slots {
                    if !visual_only
                        && slot
                            .package_hint
                            .as_ref()
                            .is_some_and(|p| !crate::modes::stated(&page.text, p))
                    {
                        return finish(state, "The cited page does not confirm a package hint.");
                    }
                    // Use the requested part number only if the page prints it verbatim.
                    if slot.name == bp.anchor_slot
                        && number.bytes().any(|b| b.is_ascii_digit())
                        && crate::names(&page.text, number)
                    {
                        slot.mpn_prefix = Some(number.into());
                    }
                }
                if json(bp).len() > 4096 {
                    return finish(state, "The circuit exceeds the review size limit.");
                }
            }
            ask(state, "blueprint-pins", Phase::Publish)
        }
        "blueprint-pins" => {
            let Ok(rows) = pins::rows_read(view) else {
                return finish(state, "Cannot verify the device pin names.");
            };
            let w = &mut state.blueprint;
            for row in &rows {
                w.missing.retain(|p| !row.name.eq_ignore_ascii_case(p));
            }
            if w.missing.is_empty() {
                return ask(state, "blueprint-review", Phase::Publish);
            }
            let (_, to) = pins::span_of(w.from, pins::CHUNK, state.terminals);
            if rows.is_empty() || to >= state.terminals {
                return finish(state, "The circuit references unknown device pins.");
            }
            w.from = to + 1;
            ask(state, "blueprint-pins", Phase::Publish)
        }
        "blueprint-list" => {
            let Some(d) = targets(state, view) else {
                return finish(state, "No eligible project block was found.");
            };
            state.asking = Some(d);
            state.blueprint.revision = state.revision;
            ask(state, "blueprint-target", Phase::Publish)
        }
        "blueprint-set" => record(
            state,
            Some(state.blueprint.target),
            &format!(
                "Attached to block {}. Check slot bindings before using it.",
                state.blueprint.target
            ),
        ),
        _ => Vec::new(),
    }
}

fn evidence(state: &State) -> Evidence {
    Evidence {
        source: Source::Document,
        reference: state.pages.document.clone(),
        page: state.pages.reference_circuit,
        location: "Reference circuit".into(),
        quote: pins::cut(state.blueprint.quote.clone()),
    }
}

fn card(state: &State, bp: &Blueprint) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Component<'a> {
        name: &'a str,
        role: String,
        package: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Connection<'a> {
        index: String,
        from: String,
        to: String,
        net: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Review<'a> {
        title: String,
        summary: String,
        source: Evidence,
        slots: Vec<Component<'a>>,
        edges: Vec<Connection<'a>>,
    }
    json(&Review {
        title: format!("Review the reference circuit for {}", state.part),
        summary: if state.blueprint.visual_only {
            format!(
                "Page {} has no searchable text; verify the caption and each connection visually against the rendered datasheet image. The device is {}. An asterisk means either terminal. This blueprint describes connectivity only. Attaching it to a block leaves wiring and placement unchanged.",
                state.pages.reference_circuit, bp.anchor_slot
            )
        } else {
            format!(
                "Compare each connection with page {}. The device is {}. An asterisk means either terminal. This blueprint describes connectivity only. Attaching it to a block leaves wiring and placement unchanged.",
                state.pages.reference_circuit, bp.anchor_slot
            )
        },
        source: evidence(state),
        slots: bp
            .slots
            .iter()
            .map(|s| Component {
                name: &s.name,
                role: if s.optional {
                    format!("{} (optional)", s.role)
                } else {
                    s.role.clone()
                },
                package: s.package_hint.as_deref().unwrap_or_default(),
            })
            .collect(),
        edges: bp
            .topology
            .iter()
            .enumerate()
            .map(|(i, e)| Connection {
                index: (i + 1).to_string(),
                from: format!("{}.{}", e.from_slot, e.from_pin),
                to: format!("{}.{}", e.to_slot, e.to_pin),
                net: e.net_tag.as_deref().unwrap_or_default(),
            })
            .collect(),
    })
}

fn targets(state: &State, view: &str) -> Option<Decision> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Template {
        template_block: u64,
    }
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Part {
        designator: String,
    }
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Block {
        id: u64,
        name: String,
        board_locked: bool,
        #[serde(default)]
        has_blueprint: bool,
        template: Option<Template>,
        parts: Vec<Part>,
    }
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Blocks {
        #[serde(rename = "/result")]
        blocks: Vec<Block>,
    }
    let blocks = decoded::<Blocks>(view, "block.list").ok()?.blocks;
    let required = state
        .blueprint
        .result()?
        .slots
        .iter()
        .filter(|s| !s.optional)
        .count();
    let mut candidates = vec![Candidate {
        value: KEEP.into(),
        title: "Keep in result only".into(),
        evidence: vec![evidence(state)],
    }];
    for b in &blocks {
        // Do not change any inherited template, including a template source.
        if b.board_locked
            || b.has_blueprint
            || b.template.is_some()
            || b.parts.len() < required
            || blocks.iter().any(|other| {
                other
                    .template
                    .as_ref()
                    .is_some_and(|t| t.template_block == b.id)
            })
        {
            continue;
        }
        let parts = b
            .parts
            .iter()
            .map(|p| p.designator.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        candidates.push(Candidate {
            value: b.id.to_string(),
            title: pins::cut(format!("#{} {} ({parts})", b.id, b.name)),
            evidence: vec![evidence(state)],
        });
        if candidates.len() == 6 {
            break;
        }
    }
    (candidates.len() > 1).then(|| Decision {
        id: ID.into(),
        kind: KIND.into(),
        question: "Which existing block contains this circuit? Check the members before attaching."
            .into(),
        answer: None,
        status: Status::Person,
        candidates,
    })
}

#[cfg(test)]
pub fn answered(state: &mut State, what: &str, action: &str, values: &str) -> Vec<Request> {
    answered_by(state, what, action, values, "person")
}

pub fn answered_by(
    state: &mut State,
    what: &str,
    action: &str,
    values: &str,
    actor: &str,
) -> Vec<Request> {
    state.blueprint.actor = crate::respondent(actor).into();
    if what == "blueprint-review" {
        match action {
            "leave" => return finish(state, "Skipped during review."),
            KEEP | "attach" => state.blueprint.reviewed = true,
            _ => return ask(state, what, Phase::Publish),
        }
        if action == "attach" {
            return ask(state, "blueprint-list", Phase::Publish);
        }
    } else if what == "blueprint-target" {
        #[derive(Deserialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct Choice {
            value: String,
        }
        let chosen = decoded::<Choice>(values, "target block").ok().filter(|c| {
            state.asking.as_ref().is_some_and(|d| {
                d.candidates
                    .iter()
                    .any(|candidate| candidate.value == c.value)
            })
        });
        let Some(chosen) = chosen else {
            return ask(state, what, Phase::Publish);
        };
        if let Ok(id) = chosen.value.parse() {
            state.blueprint.target = id;
            return ask(state, "blueprint-set", Phase::Publish);
        }
    }
    finish(state, "Kept separately from project blocks.")
}

fn finish(state: &mut State, why: &str) -> Vec<Request> {
    record(state, None, why)
}

fn record(state: &mut State, applied: Option<u64>, why: &str) -> Vec<Request> {
    let reviewed = state.blueprint.reviewed;
    let checked = state.blueprint.blueprint.is_some() && state.blueprint.missing.is_empty();

    let summary = pins::cut(format!(
        "Reference circuit{}: {why}",
        if reviewed {
            " included in result"
        } else {
            " omitted"
        }
    ));
    if !checked {
        state.flag("blueprint.incomplete", None, summary.clone());
    } else if reviewed && applied.is_none() && state.blueprint.target != 0 {
        state.flag("blueprint.unattached", None, summary.clone());
    }
    let mut d = state.asking.take().unwrap_or_else(|| {
        decision(
            ID,
            KIND,
            "Keep this reference circuit?".into(),
            answer("none", "model", String::new(), Vec::new(), Confidence::Low),
            Status::Unverified,
        )
    });
    let value = if let Some(id) = applied {
        id.to_string()
    } else if reviewed {
        KEEP.into()
    } else {
        "none".into()
    };
    let visual_only = state.blueprint.visual_only;
    d.answer = Some(answer(
        &value,
        if checked {
            crate::respondent(&state.blueprint.actor)
        } else {
            "model"
        },
        summary,
        if checked && visual_only {
            vec![
                verified(
                    "on-page",
                    false,
                    "Page has no searchable text; caption relies on visual review.",
                ),
                verified("pins-checked", true, "Device pin names checked."),
            ]
        } else if checked {
            vec![verified(
                "on-page",
                true,
                "Caption and device pin names checked.",
            )]
        } else {
            Vec::new()
        },
        if checked && !visual_only {
            Confidence::High
        } else if checked {
            Confidence::Medium
        } else {
            Confidence::Low
        },
    ));
    d.status = if checked && (!visual_only || reviewed) {
        Status::Settled
    } else {
        Status::Unverified
    };
    if d.candidates.is_empty() && checked {
        d.candidates.push(Candidate {
            value,
            title: "Reference circuit".into(),
            evidence: vec![evidence(state)],
        });
    }
    if !reviewed {
        state.blueprint = Work::default();
    }
    let mut requests = vec![Request::Record { decisions: vec![d] }];
    requests.extend(crate::publish::start(state));
    requests
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIGURE: &str = r#"{"quote":"Typical application","anchor_slot":"U1",
        "slots":[{"name":"U1","role":"ic"},{"name":"C1","role":"capacitor"}],
        "topology":[{"from_slot":"U1","from_pin":"VIN","to_slot":"C1","to_pin":"*","net_tag":"VIN"},
                    {"from_slot":"C1","from_pin":"*","to_slot":"U1","to_pin":"GND"}]}"#;
    const ROWS: &str =
        r#"{"/rows":[{"at":1,"row":"r1","name":"VIN"},{"at":2,"row":"r2","name":"GND"}]}"#;
    const CAPTION: &str = r#"{"/text":"Fig. 1. Typical application EXR-6"}"#;

    fn proposal(figure: &str) -> Result<State, String> {
        let mut s = crate::tests::started("EXR-6")?;
        s.open.clear();
        s.pages.reference_circuit = 3;
        s.pages.document = "a.pdf".into();
        s.terminals = 2;
        s.pin_doc = "pin_1".into();
        modelled(&mut s, &[figure.into()], String::new());
        Ok(s)
    }

    fn preview() -> Result<State, String> {
        let mut s = proposal(FIGURE)?;
        replied(
            &mut s,
            "blueprint-cite",
            String::new(),
            CAPTION,
            None,
            false,
        );
        let requests = replied(&mut s, "blueprint-pins", String::new(), ROWS, None, false);
        assert!(
            matches!(requests.as_slice(), [Request::Item{layout, data, ..}] if layout == FORM && data.contains("U1.VIN") && data.contains("C1.*"))
        );
        assert!(s.blueprint.result().is_none());
        Ok(s)
    }

    #[test]
    fn keeps_separate_circuit_only_after_review() -> Result<(), String> {
        let mut s = preview()?;
        let requests = answered(&mut s, "blueprint-review", KEEP, "{}");
        assert!(
            matches!(requests.as_slice(), [Request::Record{..}, Request::Call{entry,..}] if entry == "assist.document_text")
        );
        let bp = s.blueprint.result().ok_or("missing blueprint")?;
        assert!(bp.source.contains("a.pdf p. 3"));
        assert_eq!(bp.topology.len(), 2);
        assert_eq!(bp.slots[0].mpn_prefix.as_deref(), Some("EXR-6"));
        assert_eq!(decoded::<Blueprint>(&json(bp), FORM)?.anchor_slot, "U1");
        let mut s = preview()?;
        answered(&mut s, "blueprint-review", "leave", "{}");
        assert!(s.blueprint.result().is_none());
        Ok(())
    }

    #[test]
    fn rejects_uncited_or_invented_connections_and_scripts() -> Result<(), String> {
        for text in [
            FIGURE.replace("VIN", "*"),
            FIGURE.replace("C1", "U1"),
            FIGURE.replace("capacitor", "script"),
            FIGURE.replace("C1\",\"from_pin", "C2\",\"from_pin"),
            FIGURE.replace("\"quote\":", "\"rules\":[],\"quote\":"),
        ] {
            assert!(proposal(&text)?.blueprint.blueprint.is_none(), "{text}");
        }
        let mut s = proposal(FIGURE)?;
        replied(
            &mut s,
            "blueprint-cite",
            String::new(),
            r#"{"/text":"Different application"}"#,
            None,
            false,
        );
        assert!(s.blueprint.blueprint.is_none());
        let mut s = proposal(FIGURE)?;
        replied(
            &mut s,
            "blueprint-cite",
            String::new(),
            CAPTION,
            None,
            false,
        );
        replied(
            &mut s,
            "blueprint-pins",
            String::new(),
            &ROWS.replace("VIN", "OUT"),
            None,
            false,
        );
        assert!(s.blueprint.blueprint.is_none());
        Ok(())
    }

    #[test]
    fn only_a_chosen_unlocked_untemplated_empty_target_can_be_written() -> Result<(), String> {
        let mut s = preview()?;
        s.revision = 42;
        answered(&mut s, "blueprint-review", "attach", "{}");
        let view = r#"{"/result":[
          {"id":1,"name":"old","board_locked":false,"has_blueprint":true,"parts":[{"designator":"U1"},{"designator":"C1"}]},
          {"id":2,"name":"locked","board_locked":true,"parts":[{"designator":"U2"},{"designator":"C2"}]},
          {"id":3,"name":"template","board_locked":false,"parts":[{"designator":"U3"},{"designator":"C3"}]},
          {"id":4,"name":"linked","board_locked":false,"template":{"template_block":3},"parts":[{"designator":"U4"},{"designator":"C4"}]},
          {"id":5,"name":"chosen","board_locked":false,"parts":[{"designator":"U5"},{"designator":"C5"}]}]}"#;
        let requests = replied(&mut s, "blueprint-list", String::new(), view, None, false);
        assert!(
            matches!(requests.as_slice(),[Request::Decide{decision,recommended,..}] if recommended == KEEP && decision.candidates.len() == 2)
        );
        let bad = answered(&mut s, "blueprint-target", "", r#"{"value":"1"}"#);
        assert!(matches!(bad.as_slice(), [Request::Decide { .. }]));
        let edit = answered(&mut s, "blueprint-target", "", r#"{"value":"5"}"#);
        assert!(matches!(edit.as_slice(),[Request::Call{entry,params,..}]
            if entry == "block.set_blueprint" && params.contains(r#""expected_revision":42"#) && params.contains(r#""id":5"#) && params.contains(r#""anchor_slot":"U1""#)));
        Ok(())
    }

    #[test]
    fn image_only_circuit_page_preserves_blueprint_for_visual_review() -> Result<(), String> {
        let mut s = proposal(FIGURE)?;
        s.blueprint.image = "blob:page5_png".into();
        // Image-only PDF returns empty text on page 5, but rendered image was supplied.
        let reqs = replied(
            &mut s,
            "blueprint-cite",
            String::new(),
            r#"{"/text":"=== page 5 ===\n\n"}"#,
            None,
            false,
        );
        assert!(
            s.blueprint.blueprint.is_some(),
            "blueprint must not be dropped on image-only page"
        );
        assert!(s.blueprint.visual_only);
        assert!(
            s.review_notes
                .iter()
                .any(|n| n.code == "blueprint.visual_only"),
            "{:?}",
            s.review_notes
        );
        assert!(matches!(reqs.as_slice(), [Request::Call { .. }]));
        // Device pin verification still runs and opens the review card with visual notice.
        let review_reqs = replied(&mut s, "blueprint-pins", String::new(), ROWS, None, false);
        assert!(
            matches!(review_reqs.as_slice(), [Request::Item { layout, data, .. }] if layout == FORM && data.contains("no searchable text"))
        );
        answered(&mut s, "blueprint-review", KEEP, "{}");
        assert!(s.blueprint.result().is_some());
        Ok(())
    }
}
