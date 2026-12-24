//! The pin-mode rule script (`docs/design/decision-engine.md`, "Part
//! design", step 2): the restrictions the datasheet states on the pins
//! (strapping, debug, USB, reserved pins, functions that exclude or
//! require each other), as pin rules of the made part.
//!
//! The strapping and debug rules come from the device modes
//! ([`crate::devmodes`]): one per `pin.mode` decision, citing its page,
//! so the same fact is never read twice. The model is offered the other
//! templates.
//!
//! The model never writes script. It answers typed rows: which template,
//! the pins and functions it names, the message, and the quote with its
//! page. The plugin fills the template (`data/rules/templates.json`) and
//! the engine holds every rule:
//!
//! 1. **On its page.** The quote is printed on the page it cites and names
//!    every pin the rule names (and, for an exclusion or a requirement,
//!    both functions): a rule across pins its source does not name is
//!    refused before the engine is asked.
//! 2. **It compiles.** The rules are written into the working pinout and
//!    previewed onto the made part's draft: a rule that fails or names
//!    anything undeclared is a `rule.*` finding.
//! 3. **Its cases.** `library.explain_rules` with nothing selected gives
//!    every rule `ok` (a warning that always fires is caught), and with
//!    what the rule names made active gives the rule's own verdict.
//! 4. **What it blocks.** `library.rule_sweep`: a rule that blocks a
//!    function or a pair naming a pin outside its row is refused.
//!
//! What the engine refuses goes back to the model in its words while the
//! policy allows; then the person sees every rule with its page and its
//! cases. Rules without a source on a page are written only when the
//! person accepts them. The accepted rules are applied to the made part.
use crate::{
    Phase, Request, Stage, State, answer, decision, devmodes, json, open, text_map, verified,
    written,
};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Confidence, Decision, Evidence, PLACE_CHAT, Refusal, Source, Status, Waits, limits,
};

/// The decision kind, as the manifest declares it.
pub const KIND_RULE: &str = "pin.rule";
/// The rule templates, data of the bundle.
pub const TEMPLATES: &str = "data/rules/templates.json";
/// The item that shows the rules to the person (`data/items/rules.json`).
const LAYOUT: &str = "rules";
const APPLY: &str = "apply";
/// The person's choice per rule, a column of the item.
const ACCEPT: &str = "accept";
const REMOVE: &str = "remove";
/// The longest message a rule carries (the engine's verdict message).
const MAX_MESSAGE: usize = 512;
/// The most bytes one chunk's rules may hold in the state, beside the
/// rest of it: a quarter of the step's bound.
pub const HELD_BYTES: usize = limits::STATE_BYTES / 4;
/// The owner of a run of rules through the checks: the device modes
/// make theirs per chunk; empty, the rules stage's own.
const MODES: &str = "modes";

/// One template: how many pins and functions it names, whether its
/// positive case needs a trigger function, the verdict it gives, and its
/// script with `{pin1}`, `{function1}`, … and `{message}` slots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Template {
    pub pins: u32,
    pub functions: u32,
    #[serde(default)]
    pub trigger: bool,
    pub verdict: String,
    pub script: String,
}

/// One restriction as the model reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Row {
    pub template: String,
    pub pins: Vec<String>,
    pub functions: Vec<String>,
    /// For strapping, debug, usb and reserved: a function of the first
    /// pin that sets the rule off.
    #[serde(default)]
    pub trigger: String,
    pub message: String,
    /// The words the page states it in, and the page; empty and 0 for a
    /// restriction the text does not state.
    #[serde(default)]
    pub quote: String,
    #[serde(default)]
    pub page: u32,
}

/// One rule: its row, its filled script and what the engine said.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub label: String,
    pub row: Row,
    pub script: String,
    /// The verdict with nothing selected, and with what it names active.
    #[serde(default)]
    pub negative: String,
    #[serde(default)]
    pub positive: String,
    /// Functions and pairs it blocks (the sweep).
    #[serde(default)]
    pub blocks: u32,
    /// Accepted by the person (rules without a source need it).
    #[serde(default)]
    pub accepted: bool,
    /// The person changed it in the rules item: removed it, edited its
    /// message, or accepted it without a source. Its answer is then the
    /// person's; a rule the person left as it was stays the model's.
    #[serde(default)]
    pub touched: bool,
    /// The `pin.mode` decision a strapping or debug rule is made from;
    /// empty for a rule the model read here.
    #[serde(default)]
    pub mode: String,
    /// Why it was refused (by its page or by the engine), in those words,
    /// once the model's attempts are spent or the person had accepted it:
    /// it is never written, and the rules item shows it as a finding.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refused: String,
}

impl Rule {
    fn sourced(&self) -> bool {
        self.row.page > 0 && !self.row.quote.trim().is_empty()
    }

    /// Its id while it is judged: the template and the pins and functions
    /// it names.
    fn id(&self) -> String {
        let row = &self.row;
        format!(
            "{}|{}|{}",
            row.template.trim(),
            row.pins.join(","),
            row.functions.join(",")
        )
    }
}

/// What the rules stage keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub attempts: u32,
    pub attempt: u32,
    /// Whether rules the engine refuses, and rules without a source, go
    /// to the person (the policy's `unverified` is `ask`).
    pub ask: bool,
    pub note: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, Template>,
    pub rules: Vec<Rule>,
    /// The labels written into the working pinout.
    pub written: Vec<String>,
    /// The handle of the cited pages' text.
    pub pages: String,
    /// The person or agent decided which rules are written.
    pub by_person: bool,
    /// Who answered the rules item (`"person"` or `"agent"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,
    /// `applied`, `none` (the text states none), `left` (the person wrote
    /// none), `refused` or `not reached`; empty before the stage ends.
    pub status: String,
    /// Why the stage ended as it did, in words; empty when applied.
    #[serde(default)]
    pub why: String,
    /// Whose rules are in hand: the device modes' (`modes`) or, empty,
    /// this stage's.
    #[serde(default)]
    pub owner: String,
    /// The chunk of pin-table rows in hand (its first row, 1-based, and
    /// how many it spans; 0 before the first) and how many the next may
    /// span, measured on this one.
    #[serde(default)]
    pub from: u32,
    #[serde(default)]
    pub per: u32,
    #[serde(default)]
    pub next_per: u32,
    /// Over the chunks so far: the rules applied, and the chunks left
    /// unwritten.
    #[serde(default)]
    pub applied: u32,
    #[serde(default)]
    pub left: u32,
    /// How the chunk in hand ended, while what it wrote is taken out of
    /// the working pinout (`rule-clear`).
    #[serde(default)]
    pub ended: String,
    /// The pins of the chunk in hand, as the working pinout gives them.
    #[serde(default)]
    pub pins: Vec<crate::pins::Pin>,
    /// Over the chunks so far: each refused rule with the engine's words
    /// (`label: why`), for the stage's sentence on the run's summary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
    /// The chunk's rules as judged so far, one at a time: kept, sent back
    /// or given up ([`crate::rows`]).
    #[serde(default, skip_serializing_if = "crate::rows::Judged::is_empty")]
    pub rows: crate::rows::Judged<Rule>,
    /// The word to the model about rules it gave outside the chunk, which
    /// are dropped ([`crate::rows::ignored`]); empty when none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ignored: String,
}

impl Rules {
    pub fn new(attempts: u32, ask: bool) -> Self {
        Self {
            attempts,
            ask,
            ..Self::default()
        }
    }
}

/// The rules stage, from [`crate::next`]: the pins must be in the
/// working pinout and applied, since the rules name them.
pub fn start(state: &mut State) -> Vec<Request> {
    let rules = &mut state.rules;
    rules.owner.clear();
    rules.from = 1;
    rules.per = crate::pins::CHUNK;
    rules.next_per = rules.per;
    rules.applied = 0;
    rules.left = 0;
    rules.refused.clear();
    if state.pins != "applied" || state.pin_doc.is_empty() {
        return finish(state, "not reached", "the pins were not applied.");
    }
    if state.rules.templates.is_empty() {
        return crate::ask(state, "rule-templates", Phase::Rules);
    }
    read(state)
}

/// The chunk in hand afresh: the model's request for the restrictions
/// whose first pin is in its rows.
fn read(state: &mut State) -> Vec<Request> {
    let rules = &mut state.rules;
    rules.attempt = 1;
    rules.note.clear();
    rules.rules.clear();
    rules.rows.clear();
    rules.ignored.clear();
    rules.written.clear();
    rules.by_person = false;
    rules.ended.clear();
    // The chunk's pins first, as the working pinout gives them.
    crate::ask(state, "rule-pins", Phase::Rules)
}

/// The rows of the chunk in hand, 1-based and inclusive.
fn span(state: &State) -> (u32, u32) {
    crate::pins::span_of(state.rules.from, state.rules.per, state.terminals)
}

/// The device modes' strapping and debug rules for the chunk of mode rows
/// just held ([`devmodes`]), through this stage's checks: written,
/// previewed, explained and swept, then applied. They are sourced (each
/// quote was held to its page) and are the model's no more: what the
/// engine refuses is recorded unwritten. The device modes go on from
/// [`devmodes::rules_done`].
pub fn mode_rules(state: &mut State) -> Vec<Request> {
    state.rules.owner = MODES.into();
    if state.rules.templates.is_empty() {
        return crate::ask(state, "rule-templates", Phase::Devices);
    }
    begin_modes(state)
}

fn begin_modes(state: &mut State) -> Vec<Request> {
    let made = from_modes(state);
    let rules = &mut state.rules;
    rules.rules = made;
    rules.written.clear();
    rules.by_person = false;
    rules.ended.clear();
    if rules.rules.is_empty() {
        rules.owner.clear();
        return crate::devmodes::rules_done(state);
    }
    crate::ask(state, "rule-edit", Phase::Devices)
}

/// The templates the model is offered: all but those the device modes
/// fill ([`devmodes::KINDS`]), so one fact is read once.
fn offered(templates: &BTreeMap<String, Template>) -> BTreeMap<String, Template> {
    templates
        .iter()
        .filter(|(name, _)| !devmodes::KINDS.contains(&name.as_str()))
        .map(|(name, t)| (name.clone(), t.clone()))
        .collect()
}

/// Strapping condition on a pin's configured pull/initial options for a
/// required reset level (`low` or `high`), or any explicit level when the
/// pin's required reset level depends on the chosen mode.
fn strap_level_guard(level: Option<&str>) -> &'static str {
    match level {
        Some(devmodes::LOW) => r#"p == "up" || i == "high""#,
        Some(devmodes::HIGH) => r#"p == "down" || i == "low""#,
        _ => r#"p != "" || i != """#,
    }
}

/// Build the Rhai script for a strapping rule on `pin`.
///
/// - When the pin has an alternate function (`has_trigger`), warn if the pin
///   is reassigned away from `default` OR if its pull/initial option conflicts
///   with the strapping requirement. Preserves `f != "" && f != "{default}"`.
/// - When the pin has only a single function (no alternate function), still
///   retain the strapping rule by checking its pull/initial options so accepted
///   strap rules are never silently dropped.
fn strapping_script(
    pin: &str,
    default: &str,
    has_trigger: bool,
    level: Option<&str>,
    message: &str,
) -> String {
    let pin = pin.trim();
    let msg = literal(message.trim());
    let guard = strap_level_guard(level);
    if has_trigger {
        format!(
            "let f = function(\"{pin}\"); let p = option(\"{pin}\", \"pull\"); let i = option(\"{pin}\", \"initial\"); if (f != \"\" && f != \"{default}\") || ({guard}) {{ warn(\"{msg}\", [\"{pin}\"]) }} else {{ ok() }}"
        )
    } else {
        format!(
            "let p = option(\"{pin}\", \"pull\"); let i = option(\"{pin}\", \"initial\"); if {guard} {{ warn(\"{msg}\", [\"{pin}\"]) }} else {{ ok() }}"
        )
    }
}

/// Whether `rule` expects a function-selection positive case in `explain_rules`.
/// Option-only strapping rules (on single-function pins with no alternate
/// function) cannot be triggered by selecting another function, so their
/// verification relies on `negative == "ok"`, compile check, and `rule_sweep`.
fn needs_positive_case(rule: &Rule) -> bool {
    match rule.row.template.as_str() {
        "exclusion" | "requirement" => true,
        _ => !rule.row.trigger.is_empty(),
    }
}

/// The strapping and debug rules from the `pin.mode` decisions held in this
/// chunk, citing their pages.
///
/// - Strapping modes for the same pin are grouped so a pin participating in
///   multiple mutually exclusive modes (e.g. high in one mode, low in another)
///   produces ONE mode-dependent strapping rule instead of contradictory
///   unconditional warnings.
/// - Single-function strapping pins (no alternate function besides their only
///   function) are retained via pull/initial option checks rather than dropped.
/// - A don't-care gives no rule; a debug rule is made where the debug function
///   is the pin's default and another function can replace it.
fn from_modes(state: &State) -> Vec<Rule> {
    let devices = &state.devices;
    if !devices.held {
        return Vec::new();
    }
    let mut rules: Vec<Rule> = Vec::new();
    let mut strap_order: Vec<String> = Vec::new();
    let mut strap_by_pin: BTreeMap<String, Vec<&devmodes::Mode>> = BTreeMap::new();

    for mode in &devices.modes {
        let pin = mode.pin.trim();
        let taken = mode.state.trim();
        let Some(held) = devices.pins.iter().find(|p| p.name == pin) else {
            continue;
        };
        if mode.kind == devmodes::STRAPPING {
            if taken != devmodes::DONT_CARE {
                if !strap_by_pin.contains_key(pin) {
                    strap_order.push(pin.to_string());
                }
                strap_by_pin.entry(pin.to_string()).or_default().push(mode);
            }
            continue;
        }
        if mode.kind != devmodes::DEBUG {
            continue;
        }
        let default = devmodes::default_of(state, pin);
        let Some(default) = default.filter(|d| *d == taken) else {
            continue;
        };
        let trigger = held
            .functions
            .iter()
            .map(String::as_str)
            .find(|l| *l != default);
        let (Some(trigger), Some(template)) =
            (trigger, state.rules.templates.get(mode.kind.as_str()))
        else {
            continue;
        };
        let message = format!(
            "{pin} is {taken} in the {} mode: another function takes it away.",
            mode.mode
        );
        let row = Row {
            template: mode.kind.clone(),
            pins: vec![pin.to_string()],
            functions: vec![default.to_string()],
            trigger: trigger.to_string(),
            message,
            quote: mode.quote.text(),
            page: mode.page,
        };
        let script = fill(template, &row);
        let label = label(&row, &rules);
        rules.push(Rule {
            label,
            row,
            script,
            mode: mode.id(),
            ..Rule::default()
        });
    }

    if !state.rules.templates.contains_key(devmodes::STRAPPING) {
        return rules;
    }

    for pin in strap_order {
        let Some(modes) = strap_by_pin.remove(&pin) else {
            continue;
        };
        let Some(held) = devices.pins.iter().find(|p| p.name == pin) else {
            continue;
        };
        let Some(first) = modes.first().copied() else {
            continue;
        };
        let default = devmodes::default_of(state, &pin).unwrap_or("");
        let trigger = held
            .functions
            .iter()
            .map(String::as_str)
            .find(|l| *l != default);
        let first_state = first.state.trim();
        let uniform_level = modes
            .iter()
            .all(|m| m.state.trim() == first_state)
            .then_some(first_state);
        let raw_message = if modes.len() == 1 {
            format!(
                "{pin} is read at reset: the {} mode needs it {first_state} ({} as printed).",
                first.mode,
                first.printed.trim()
            )
        } else {
            let clauses: Vec<String> = modes
                .iter()
                .map(|m| {
                    format!(
                        "{} needs {} ({} as printed)",
                        m.mode,
                        m.state.trim(),
                        m.printed.trim()
                    )
                })
                .collect();
            if uniform_level.is_some() {
                format!("{pin} is read at reset: {}.", clauses.join("; "))
            } else {
                format!(
                    "{pin} is read at reset (mode-dependent): {}. Verify reset level for the selected mode.",
                    clauses.join("; ")
                )
            }
        };
        let message = crate::cut_to(&raw_message, MAX_MESSAGE);
        let quote = if modes.len() == 1 {
            first.quote.text()
        } else {
            modes
                .iter()
                .map(|m| m.quote.text())
                .collect::<Vec<_>>()
                .join(" \u{2026} ")
        };
        let script = strapping_script(&pin, default, trigger.is_some(), uniform_level, &message);
        let row = Row {
            template: devmodes::STRAPPING.into(),
            pins: vec![pin.clone()],
            functions: vec![default.to_string()],
            trigger: trigger.unwrap_or_default().to_string(),
            message,
            quote,
            page: first.page,
        };
        let label = label(&row, &rules);
        let mode_ids = modes
            .iter()
            .map(|m| m.id())
            .collect::<Vec<_>>()
            .join(", ");
        rules.push(Rule {
            label,
            row,
            script,
            mode: mode_ids,
            ..Rule::default()
        });
    }
    rules
}

/// The request an open entry of this stage stands for.
pub fn request(state: &State, what: &str, id: u32, sheet: u32) -> Option<Request> {
    let rules = &state.rules;
    let call = |entry: &str, params: String, want: &[&str]| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    Some(match what {
        "rule-pins" => {
            let (from, to) = span(state);
            crate::pins::rows_call(state, id, from, to)
        }
        "rule-templates" => Request::Data {
            id,
            file: TEMPLATES.into(),
            want: vec!["/templates".into()],
        },
        "rules" => Request::Model {
            id,
            prompt: "pin-rules".into(),
            values: text_map(&[
                ("attempt", rules.attempt.to_string()),
                ("note", rules.note.clone()),
                ("part", state.part.clone()),
                ("pages", state.pages.pin_pages_words()),
                ("templates", template_list(&offered(&rules.templates))),
                ("from", span(state).0.to_string()),
                ("to", span(state).1.to_string()),
            ]),
            context: vec![state.pin_text.clone()],
            schema: "pin-rules".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "rule-cite" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", cited_pages(&rules.rules)),
            ]),
            &[],
        ),
        "rule-page" => Request::Data {
            id,
            file: rules.pages.clone(),
            want: vec!["/text".into()],
        },
        "rule-edit" => call("assist.pinout_edit", edit_params(state), &["/handle"]),
        // Take out what the chunk in hand wrote: it ended unwritten.
        "rule-clear" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Doc<'a> {
                handle: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Rules<'a> {
                remove: &'a [String],
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Clear<'a> {
                doc: Doc<'a>,
                rules: Rules<'a>,
            }
            call(
                "assist.pinout_edit",
                json(&Clear {
                    doc: Doc {
                        handle: &state.pin_doc,
                    },
                    rules: Rules {
                        remove: &rules.written,
                    },
                }),
                &["/handle"],
            )
        }
        "rule-preview" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Target {
                target: &'static str,
                id: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Preview<'a> {
                handle: &'a str,
                target: Target,
            }
            call(
                "assist.pinout_preview",
                json(&Preview {
                    handle: &state.pin_doc,
                    target: Target {
                        target: "draft",
                        id: state.component_draft,
                    },
                }),
                &["/findings"],
            )
        }
        // Sheet 0: nothing selected; sheet n: the n-th written rule's
        // positive case.
        "rule-explain" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Pick<'a> {
                pin: &'a str,
                function: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Explain<'a> {
                handle: &'a str,
                select: Vec<Pick<'a>>,
            }
            let select = sheet
                .checked_sub(1)
                .and_then(|at| written_rules(rules).nth(at as usize))
                .map(|rule| {
                    positive_case(rule)
                        .into_iter()
                        .map(|(pin, function)| Pick { pin, function })
                        .collect()
                })
                .unwrap_or_default();
            call(
                "library.explain_rules",
                json(&Explain {
                    handle: &state.pin_doc,
                    select,
                }),
                &["/rules"],
            )
        }
        "rule-sweep" => call(
            "library.rule_sweep",
            text_map(&[("handle", state.pin_doc.clone())]),
            &["/rules"],
        ),
        "rule-check" => Request::Item {
            id,
            layout: LAYOUT.into(),
            data: check_data(state),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "rule-apply" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Apply<'a> {
                handle: &'a str,
                expected_revision: u64,
            }
            call(
                "assist.pinout_apply",
                json(&Apply {
                    handle: &state.pin_doc,
                    expected_revision: state.revision,
                }),
                &[],
            )
        }
        _ => return None,
    })
}

/// The templates by name, with what each names, for the prompt.
fn template_list(templates: &BTreeMap<String, Template>) -> String {
    templates
        .iter()
        .map(|(name, t)| {
            format!(
                "{name}: {} pin(s), {} function(s){}, gives {}",
                t.pins,
                t.functions,
                if t.trigger { ", and a trigger" } else { "" },
                t.verdict
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The pages the rules cite, as the document-text entry reads them.
fn cited_pages(rules: &[Rule]) -> String {
    let mut pages: Vec<u32> = rules
        .iter()
        .filter(|r| r.sourced())
        .map(|r| r.row.page)
        .collect();
    pages.sort_unstable();
    pages.dedup();
    pages
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rules to write: sourced ones until the person decides, then the
/// ones the person accepted; never one that was refused.
fn written_rules(rules: &Rules) -> impl Iterator<Item = &Rule> {
    let by_person = rules.by_person;
    rules
        .rules
        .iter()
        .filter(|r| r.refused.is_empty())
        .filter(move |r| if by_person { r.accepted } else { r.sourced() })
}

/// Whether `why` names the rule `label` as a word of its own (so
/// `exclusion_IO3_IO6` is not found in `exclusion_IO3_IO6_2`).
fn names_rule(why: &str, label: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    why.match_indices(label).any(|(at, _)| {
        let before = why.get(..at).and_then(|s| s.chars().next_back());
        let after = why.get(at + label.len()..).and_then(|s| s.chars().next());
        !before.is_some_and(part) && !after.is_some_and(part)
    })
}

/// The rules refused in `why` (by their page or the engine): those it names, or every rule
/// in hand when it names none. Each keeps the words and is written no
/// more. How many were marked.
fn mark_refused(rules: &mut Rules, why: &str) -> usize {
    let in_hand: Vec<String> = written_rules(rules).map(|r| r.label.clone()).collect();
    let named: Vec<String> = in_hand
        .iter()
        .filter(|label| names_rule(why, label))
        .cloned()
        .collect();
    let marked = if named.is_empty() { in_hand } else { named };
    let words = crate::pins::cut(why.trim().to_string());
    for rule in rules.rules.iter_mut().filter(|r| marked.contains(&r.label)) {
        rule.refused = words.clone();
        rule.accepted = false;
    }
    for label in &marked {
        rules
            .refused
            .push(crate::pins::cut(format!("{label}: {words}")));
    }
    marked.len()
}

/// The selections that set `rule` off: its trigger on its pin, or the
/// functions it names (both, for an exclusion; the first, for a
/// requirement).
pub fn positive_case(rule: &Rule) -> Vec<(&str, &str)> {
    let row = &rule.row;
    let pin = |at: usize| row.pins.get(at).map_or("", String::as_str);
    let function = |at: usize| row.functions.get(at).map_or("", String::as_str);
    match row.template.as_str() {
        "exclusion" => vec![(pin(0), function(0)), (pin(1), function(1))],
        "requirement" => vec![(pin(0), function(0))],
        _ => vec![(pin(0), row.trigger.as_str())],
    }
}

/// Text for a Rhai string literal: quotes and backslashes escaped, line
/// breaks as spaces.
fn literal(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '"' => vec!['\\', '"'],
            '\\' => vec!['\\', '\\'],
            '\n' | '\r' | '\t' => vec![' '],
            c => vec![c],
        })
        .collect()
}

/// A name a rule may carry in a slot: no quote, backslash, brace or line
/// break, so a slot never leaves its string.
pub fn plain(name: &str) -> bool {
    !name.trim().is_empty()
        && !name
            .chars()
            .any(|c| matches!(c, '"' | '\\' | '{' | '}' | '\n' | '\r'))
}

/// The template filled with the row: `{pinN}`, `{functionN}` and
/// `{message}`.
pub fn fill(template: &Template, row: &Row) -> String {
    let mut script = template.script.clone();
    for (at, pin) in row.pins.iter().enumerate() {
        script = script.replace(&format!("{{pin{}}}", at + 1), pin.trim());
    }
    for (at, function) in row.functions.iter().enumerate() {
        script = script.replace(&format!("{{function{}}}", at + 1), function.trim());
    }
    script.replace("{message}", &literal(row.message.trim()))
}

/// What is wrong with the rows' shape, in words for the model; None when
/// nothing (each row's [`shape_why`], numbered).
#[cfg(test)]
pub fn shape(templates: &BTreeMap<String, Template>, rows: &[Row]) -> Option<String> {
    rows.iter()
        .enumerate()
        .find_map(|(at, row)| shape_why(templates, row, &format!("Rule {}", at + 1)))
}

/// What is wrong with one row's shape, in words for the model, the row
/// called `name`; None when nothing.
fn shape_why(templates: &BTreeMap<String, Template>, row: &Row, name: &str) -> Option<String> {
    let Some(template) = templates.get(&row.template) else {
        let names: Vec<&str> = templates.keys().map(String::as_str).collect();
        return Some(format!(
            "{name}: \"{}\" is not a template; give one of {}.",
            row.template,
            names.join(", ")
        ));
    };
    if row.pins.len() != template.pins as usize
        || row.functions.len() != template.functions as usize
    {
        return Some(format!(
            "{name} ({}): give {} pin(s) and {} function(s).",
            row.template, template.pins, template.functions
        ));
    }
    if let Some(bad) = row
        .pins
        .iter()
        .chain(&row.functions)
        .find(|name| !plain(name))
    {
        return Some(format!(
            "{name}: \"{bad}\" is not a pin or function name as the pin table gives it."
        ));
    }
    if template.trigger && !plain(&row.trigger) {
        return Some(format!(
            "{name} ({}): give the trigger, a function of {} that sets it off.",
            row.template,
            row.pins.first().map_or("its pin", String::as_str)
        ));
    }
    let message = row.message.trim();
    if message.is_empty() || message.len() > MAX_MESSAGE {
        return Some(format!(
            "{name}: give a message of 1 to {MAX_MESSAGE} bytes."
        ));
    }
    None
}

/// Unique labels: the template and the pins it names.
fn label(row: &Row, taken: &[Rule]) -> String {
    let base: String = format!("{}_{}", row.template, row.pins.join("_"))
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut label = base.clone();
    let mut n = 2;
    while taken.iter().any(|r| r.label == label) {
        label = format!("{base}_{n}");
        n += 1;
    }
    label
}

/// The page sections of `text` (`=== page N ===`), by page.
pub fn sections(text: &str) -> BTreeMap<u32, String> {
    let mut out: BTreeMap<u32, String> = BTreeMap::new();
    let mut at = None;
    for line in text.lines() {
        let marked = line
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok());
        match (marked, at) {
            (Some(n), _) => {
                at = Some(n);
                out.entry(n).or_default();
            }
            (None, Some(n)) => {
                let page = out.entry(n).or_default();
                page.push_str(line);
                page.push('\n');
            }
            (None, None) => {}
        }
    }
    out
}

/// Why `rule`'s source does not bear it out on `pages`; None when it does.
pub fn unsourced(rule: &Rule, pages: &BTreeMap<u32, String>) -> Option<String> {
    let row = &rule.row;
    let Some(page) = pages.get(&row.page) else {
        return Some(format!("{}: page {} was not read.", rule.label, row.page));
    };
    if !written(page, &row.quote) {
        return Some(format!(
            "{}: the quote is not printed on page {}.",
            rule.label, row.page
        ));
    }
    let named: Vec<&String> = match row.template.as_str() {
        "exclusion" | "requirement" => row.pins.iter().chain(&row.functions).collect(),
        _ => row.pins.iter().collect(),
    };
    let missing: Vec<&str> = named
        .into_iter()
        .filter(|name| !crate::pins::printed(&row.quote, name))
        .map(String::as_str)
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "{}: the quote does not name {}; a rule names only what its source states.",
            rule.label,
            missing.join(", ")
        )
    })
}

/// `assist.pinout_edit` writing the rules into the working pinout, upserted
/// by label, and removing those written before that are not among them.
fn edit_params(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Span {
        page: u32,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Written<'a> {
        label: &'a str,
        script: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<Span>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Doc<'a> {
        handle: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Rules<'a> {
        upsert: Vec<Written<'a>>,
        remove: Vec<&'a str>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Edit<'a> {
        doc: Doc<'a>,
        rules: Rules<'a>,
    }
    let rules: Vec<Written<'_>> = written_rules(&state.rules)
        .map(|r| Written {
            label: &r.label,
            script: &r.script,
            source: r.sourced().then_some(Span { page: r.row.page }),
        })
        .collect();
    let remove = state
        .rules
        .written
        .iter()
        .filter(|label| !rules.iter().any(|r| r.label == label.as_str()))
        .map(String::as_str)
        .collect();
    json(&Edit {
        doc: Doc {
            handle: &state.pin_doc,
        },
        rules: Rules {
            upsert: rules,
            remove,
        },
    })
}

/// The model's rows for the chunk in hand, read: filled into rules, then
/// held to their pages.
pub fn modelled(
    state: &mut State,
    answers: &[String],
    handles: &[String],
    said: String,
) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        rules: Vec<Row>,
    }
    let text = answers.first().filter(|text| !text.is_empty());
    if text.is_none() && !handles.is_empty() {
        // Larger than an answer the run can read: the chunk is halved.
        return too_large(state, "is larger than an answer the run can read");
    }
    let Some(read) =
        text.and_then(|text| codec::read::<Read>(text.as_bytes(), limits::EVENT_BYTES).ok())
    else {
        return refused(state, said);
    };
    // Rules already held or given up are not read again; each other row
    // is judged on its own ([`judged`]) once its pages are in hand.
    let known = state.rules.rows.settled(Rule::id);
    let (from, to) = span(state);
    // A rule whose first pin is outside the chunk is another chunk's:
    // dropped, with one word to the model, never judged or sent back.
    let (inside, outside): (Vec<Row>, Vec<Row>) = read.rules.into_iter().partition(|row| {
        let pin = row.pins.first().map_or("", |p| p.trim());
        state.rules.pins.iter().any(|p| p.name == pin)
    });
    let names: Vec<String> = outside
        .iter()
        .map(|r| format!("{} on {}", r.template.trim(), r.pins.join(", ")))
        .collect();
    state.rules.ignored = crate::rows::ignored(from, to, &names).unwrap_or_default();
    let answer_bytes = text.map_or(0, String::len);
    let mut taken: Vec<Rule> = state.rules.rows.kept.clone();
    let mut rules: Vec<Rule> = Vec::new();
    for row in inside {
        let script = state
            .rules
            .templates
            .get(&row.template)
            .map(|template| fill(template, &row))
            .unwrap_or_default();
        let rule = Rule {
            label: label(&row, &taken),
            row,
            script,
            ..Rule::default()
        };
        if known.contains(&rule.id()) {
            continue;
        }
        taken.push(rule.clone());
        rules.push(rule);
    }
    let held = json(&taken).len();
    if held > HELD_BYTES {
        return too_large(state, "holds more than the run can keep at once");
    }
    let rows = usize::try_from(to.saturating_sub(from) + 1).unwrap_or(1);
    state.rules.next_per = crate::pins::fit(
        rows,
        &[
            (answer_bytes, limits::EVENT_BYTES),
            (held, HELD_BYTES),
            (json(&state.rules.pins).len(), crate::pins::PINS_BYTES),
        ],
    );
    state.rules.rules = rules;
    state.rules.by_person = false;
    if state.rules.rules.is_empty() && state.rules.rows.is_empty() {
        return chunk_done(state, "none", "");
    }
    if state.rules.rules.iter().any(Rule::sourced) {
        crate::ask(state, "rule-cite", Phase::Rules)
    } else {
        judged(state, &BTreeMap::new())
    }
}

/// Why one rule does not hold, in words for the model; None when it does:
/// its shape (given `earlier`, the rules kept and those before it), its
/// first pin among the chunk's, and, for a rule with a source, its quote
/// printed on its page naming what it names. A rule without a source
/// holds here: it goes to the person. Each rule is judged on its own.
fn rule_why(
    state: &State,
    rule: &Rule,
    earlier: &[&Rule],
    pages: &BTreeMap<u32, String>,
) -> Option<String> {
    let row = &rule.row;
    if let Some(why) = shape_why(&offered(&state.rules.templates), row, &rule.label) {
        return Some(why);
    }
    if earlier.iter().any(|r| r.id() == rule.id()) {
        return Some(format!(
            "{}: given twice. Give each restriction once.",
            rule.label
        ));
    }
    let pin = row.pins.first().map_or("", |p| p.trim());
    if !state.rules.pins.iter().any(|p| p.name == pin) {
        let (from, to) = span(state);
        return Some(format!(
            "{}: it names {pin} first, which is not one of the pins in rows {from} to {to} of the pin table; give only the restrictions whose first pin is in those rows, naming it first.",
            rule.label
        ));
    }
    if rule.sourced() {
        return unsourced(rule, pages);
    }
    None
}

/// The rules just read, each judged on its own against `pages`
/// ([`crate::rows`]): those that hold are kept; those that do not go back
/// to the model with why while their own attempts last, then stay
/// findings, never written, for the person to see. A rule sent back that
/// the answer leaves out is withdrawn: corrected, it may name other pins
/// or functions, a rule of its own. Once none is sent back, the rules
/// kept go on to the engine's checks.
fn judged(state: &mut State, pages: &BTreeMap<u32, String>) -> Vec<Request> {
    let rules = core::mem::take(&mut state.rules.rules);
    let mut ledger = core::mem::take(&mut state.rules.rows);
    ledger.judge(
        rules,
        Rule::id,
        state.rules.attempts,
        crate::rows::LeftOut::Withdrawn,
        |rule, earlier| rule_why(state, rule, earlier, pages),
    );
    // Withdrawn: recorded, never just gone.
    let mut requests = crate::pins::records(
        ledger
            .take_withdrawn()
            .iter()
            .map(|(rule, why)| withdrawn(rule, why))
            .collect(),
    );
    if let Some(note) = ledger.note() {
        state.rules.rows = ledger;
        state.rules.note =
            crate::pins::cut(format!("{} {note}", state.rules.ignored).trim().to_string());
        state.rules.attempt = state.rules.attempt.saturating_add(1);
        requests.extend(crate::ask(state, "rules", Phase::Rules));
        return requests;
    }
    requests.extend(chunk_judged(state, ledger));
    requests
}

/// A rule sent back that the next answer left out: no rule is written,
/// and the ledger says why it went back. Its id is its own
/// (`rules/<label>/withdrawn`), never that of a rule written under the
/// same label (a corrected one, or a device mode's strapping rule).
fn withdrawn(rule: &Rule, why: &str) -> Decision {
    decision(
        &format!("rules/{}/withdrawn", rule.label),
        KIND_RULE,
        format!("Which restriction does {} state?", rule.row.pins.join(", ")),
        answer(
            "none",
            "model",
            crate::pins::cut(format!("Withdrawn by the model after: {}", why.trim())),
            Vec::new(),
            Confidence::Low,
        ),
        Status::Unverified,
    )
}

/// None sent back: the rules kept go on to the engine's checks; those
/// given up stay findings, never written.
fn chunk_judged(state: &mut State, mut ledger: crate::rows::Judged<Rule>) -> Vec<Request> {
    let (kept, dropped) = ledger.done();
    let mut whys = Vec::new();
    let mut rules = kept;
    for (mut rule, why) in dropped {
        let words = crate::pins::cut(why.trim().to_string());
        state
            .rules
            .refused
            .push(crate::pins::cut(format!("{}: {words}", rule.label)));
        rule.refused = words;
        whys.push(why);
        rules.push(rule);
    }
    state.rules.rules = rules;
    state.rules.note.clear();
    if written_rules(&state.rules).next().is_some() {
        return crate::ask(state, "rule-edit", Phase::Rules);
    }
    if state.rules.rules.is_empty() {
        return chunk_done(state, "none", "");
    }
    if !state.rules.ask && state.rules.rules.iter().all(|r| !r.refused.is_empty()) {
        let why = whys.join(" ");
        let mut requests = crate::pins::records(decisions(state));
        requests.extend(chunk_done(state, "refused", &why));
        return requests;
    }
    to_person(state)
}

/// The chunk in hand is too large for the wire (`what`): asked again over
/// half its rows. A single row that does not fit leaves its restrictions
/// unwritten, with why, and the next row goes on.
fn too_large(state: &mut State, what: &str) -> Vec<Request> {
    let (from, to) = span(state);
    let rows = to.saturating_sub(from) + 1;
    if rows > 1 {
        state.rules.per = (rows / 2).max(1);
        state.rules.next_per = state.rules.per;
        return read(state);
    }
    let why = format!("the restrictions of row {from} alone {what}.");
    state.rules.note = crate::pins::cut(why.clone());
    chunk_done(state, "refused", &why)
}

/// The chunk in hand ended (`applied`, `none`, `left` or `refused`):
/// what it wrote and left unapplied is taken out first; then the next
/// chunk, or the stage's end. The device modes' rules go back to them.
fn chunk_done(state: &mut State, ended: &str, why: &str) -> Vec<Request> {
    let rules = &mut state.rules;
    if ended == "applied" {
        rules.applied = rules
            .applied
            .saturating_add(u32::try_from(written_rules(rules).count()).unwrap_or(u32::MAX));
        rules.written.clear();
    } else if ended != "none" {
        rules.left = rules.left.saturating_add(1);
        rules.why = crate::pins::cut(why.to_string());
    }
    if !rules.written.is_empty() {
        rules.ended = ended.into();
        return crate::ask(state, "rule-clear", Phase::Rules);
    }
    advance(state)
}

/// On from a chunk whose rules are applied or taken out.
fn advance(state: &mut State) -> Vec<Request> {
    if state.rules.owner == MODES {
        state.rules.owner.clear();
        state.rules.rules.clear();
        return crate::devmodes::rules_done(state);
    }
    let (_, to) = span(state);
    if to < state.terminals {
        state.rules.from = to + 1;
        state.rules.per = state.rules.next_per.max(1);
        return read(state);
    }
    let rules = &state.rules;
    let (status, why) = match (rules.applied, rules.left) {
        (_, 0) if rules.applied > 0 => ("applied", String::new()),
        (0, 0) => (
            "none",
            "the datasheet states no restriction on the pins.".to_string(),
        ),
        _ => ("left", rules.why.clone()),
    };
    finish(state, status, &why)
}

/// A call's reply for an entry of this stage.
pub fn replied(
    state: &mut State,
    what: &str,
    sheet: u32,
    handle: String,
    view: &str,
    refusal: Option<Refusal>,
) -> Vec<Request> {
    match (what, refusal) {
        ("rule-templates", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Read {
                #[serde(rename = "/templates", default)]
                templates: BTreeMap<String, Template>,
            }
            if refusal.is_none() {
                let read: Read = decode!(state, view, "the engine's reply");
                state.rules.templates = read.templates;
            }
            if state.rules.templates.is_empty() {
                if state.rules.owner == MODES {
                    state.rules.owner.clear();
                    return crate::devmodes::rules_done(state);
                }
                return finish(state, "refused", "the bundle's rule templates do not read.");
            }
            if state.rules.owner == MODES {
                return begin_modes(state);
            }
            read(state)
        }
        ("rule-pins", None) => {
            let pins = match crate::pins::rows_read(view) {
                Ok(pins) => pins,
                Err(why) => return crate::unreadable(state, why),
            };
            if let Some(per) = crate::pins::pins_fit(&pins) {
                // More than the state keeps at once: fewer rows a chunk.
                state.rules.per = per;
                state.rules.next_per = per;
                return crate::ask(state, "rule-pins", Phase::Rules);
            }
            state.rules.pins = pins;
            crate::ask(state, "rules", Phase::Rules)
        }
        ("rule-pins", Some(refusal)) => finish(
            state,
            "left",
            &format!("the pins could not be read: {}", refusal.message),
        ),
        ("rule-cite", None) => {
            state.rules.pages = handle;
            crate::ask(state, "rule-page", Phase::Rules)
        }
        ("rule-cite", Some(refusal)) => refused(
            state,
            format!("The cited pages could not be read: {}", refusal.message),
        ),
        ("rule-page", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Page {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let page: Page = match refusal {
                None => decode!(state, view, "the engine's reply"),
                Some(_) => Page::default(),
            };
            judged(state, &sections(&page.text))
        }
        ("rule-edit", None) => {
            state.rules.written = written_rules(&state.rules)
                .map(|r| r.label.clone())
                .collect();
            crate::ask(state, "rule-preview", Phase::Rules)
        }
        ("rule-edit", Some(refusal)) => refused(
            state,
            format!("The rules do not go into the pinout: {}", refusal.message),
        ),
        ("rule-preview", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Finding {
                #[serde(default)]
                code: String,
                #[serde(default)]
                message: String,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Found {
                #[serde(rename = "/findings", default)]
                findings: Vec<Finding>,
            }
            if let Some(refusal) = refusal {
                return refused(
                    state,
                    format!(
                        "The pinout with the rules does not preview: {}",
                        refusal.message
                    ),
                );
            }
            let found: Found = decode!(state, view, "the engine's reply");
            let failed: Vec<String> = found
                .findings
                .into_iter()
                .filter(|f| f.code.starts_with("rule."))
                .map(|f| f.message)
                .collect();
            if !failed.is_empty() {
                return refused(state, failed.join(" "));
            }
            explain(state)
        }
        ("rule-explain", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Verdict {
                #[serde(default)]
                verdict: String,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Explained {
                #[serde(default)]
                label: String,
                #[serde(default)]
                verdict: Option<Verdict>,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Read {
                #[serde(rename = "/rules", default)]
                rules: Vec<Explained>,
            }
            let read: Read = match &refusal {
                None => decode!(state, view, "the engine's reply"),
                Some(_) => Read::default(),
            };
            let said = |label: &str| {
                read.rules
                    .iter()
                    .find(|e| e.label == label)
                    .map_or("failed".to_string(), |e| {
                        e.verdict
                            .as_ref()
                            .map_or("failed".to_string(), |v| v.verdict.clone())
                    })
            };
            let positive = (sheet > 0)
                .then(|| written_rules(&state.rules).nth(sheet as usize - 1))
                .flatten()
                .map(|r| r.label.clone());
            if sheet == 0 {
                for rule in &mut state.rules.rules {
                    rule.negative = said(&rule.label);
                }
            } else if let Some(label) = positive {
                let verdict = match &refusal {
                    Some(refusal) => format!("refused: {}", refusal.message),
                    None => said(&label),
                };
                if let Some(rule) = state.rules.rules.iter_mut().find(|r| r.label == label) {
                    rule.positive = verdict;
                }
            }
            if state.open.iter().any(|o| o.what == "rule-explain") {
                return Vec::new();
            }
            let wrong: Vec<String> = written_rules(&state.rules)
                .filter_map(|rule| cases_wrong(state, rule))
                .collect();
            if wrong.is_empty() {
                crate::ask(state, "rule-sweep", Phase::Rules)
            } else {
                refused(state, wrong.join(" "))
            }
        }
        ("rule-sweep", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Blocks {
                #[serde(default)]
                label: String,
                #[serde(default)]
                sourced: bool,
                #[serde(default)]
                alone: u32,
                #[serde(default)]
                pairs: u32,
                #[serde(default)]
                listed: Vec<String>,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Read {
                #[serde(rename = "/rules", default)]
                rules: Vec<Blocks>,
            }
            if let Some(refusal) = refusal {
                return refused(
                    state,
                    format!("The rules could not be swept: {}", refusal.message),
                );
            }
            let read: Read = decode!(state, view, "the engine's reply");
            let mut wrong = Vec::new();
            for blocks in &read.rules {
                let Some(rule) = state
                    .rules
                    .rules
                    .iter_mut()
                    .find(|r| r.label == blocks.label)
                else {
                    continue;
                };
                rule.blocks = blocks.alone.saturating_add(blocks.pairs);
                let outside: Vec<&String> = blocks
                    .listed
                    .iter()
                    .filter(|item| {
                        item.split(" + ").any(|one| {
                            let pin = one.split('.').next().unwrap_or_default();
                            !rule.row.pins.iter().any(|p| p == pin)
                        })
                    })
                    .collect();
                if !outside.is_empty() {
                    wrong.push(format!(
                        "{} blocks what it does not name: {}.",
                        rule.label,
                        outside
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                } else if !blocks.sourced && !rule.accepted {
                    wrong.push(format!(
                        "{} blocks {} without a source.",
                        rule.label, rule.blocks
                    ));
                }
            }
            if !wrong.is_empty() {
                return refused(state, wrong.join(" "));
            }
            // Rules without a source wait for the person; so does a chunk
            // with a refused rule, which the item names.
            if !state.rules.by_person
                && state.rules.ask
                && state
                    .rules
                    .rules
                    .iter()
                    .any(|r| !r.sourced() || !r.refused.is_empty())
            {
                return to_person(state);
            }
            let mut requests = crate::pins::records(decisions(state));
            requests.extend(crate::ask(state, "rule-apply", Phase::Rules));
            requests
        }
        ("rule-apply", None) => chunk_done(state, "applied", ""),
        ("rule-clear", _) => {
            state.rules.written.clear();
            advance(state)
        }
        // Refused at the last step: the rules it names are findings, and
        // the person sees them (an accepted rule never vanishes unsaid).
        ("rule-apply", Some(refusal)) => refused(
            state,
            format!("the rules were not applied: {}", refusal.message),
        ),
        _ => Vec::new(),
    }
}

/// The verdict cases of every written rule: nothing selected, then each
/// rule's positive case (when it has a function-selection trigger), a parallel group.
fn explain(state: &mut State) -> Vec<Request> {
    state.phase = Phase::Rules;
    let mut requests = Vec::new();
    let zero = open(state, "rule-explain", 0);
    if let Some(request) = request(state, &zero.what, zero.id, zero.sheet) {
        requests.push(request);
    }
    let positive_sheets: Vec<u32> = written_rules(&state.rules)
        .enumerate()
        .filter(|(_, rule)| needs_positive_case(rule))
        .map(|(idx, _)| u32::try_from(idx + 1).unwrap_or(0))
        .collect();
    for sheet in positive_sheets {
        let entry = open(state, "rule-explain", sheet);
        if let Some(request) = request(state, &entry.what, entry.id, entry.sheet) {
            requests.push(request);
        }
    }
    requests
}

/// Why `rule`'s cases are not its own; None when they are: `ok` with
/// nothing selected, the template's verdict with what it names active.
fn cases_wrong(state: &State, rule: &Rule) -> Option<String> {
    let verdict = state
        .rules
        .templates
        .get(&rule.row.template)
        .map_or("", |t| t.verdict.as_str());
    if rule.negative != "ok" {
        return Some(format!(
            "{} gives {} with nothing selected, so it fires on every design: it may fire only when what it names is used.",
            rule.label, rule.negative
        ));
    }
    if needs_positive_case(rule) && rule.positive != verdict {
        return Some(format!(
            "{} gives {} when {} is active, not {verdict}.",
            rule.label,
            rule.positive,
            positive_case(rule)
                .iter()
                .map(|(pin, function)| format!("{pin}.{function}"))
                .collect::<Vec<_>>()
                .join(" and ")
        ));
    }
    None
}

/// The rules the engine refused: asked again with its words while the
/// policy allows, then the person where the policy asks, else none is
/// written.
fn refused(state: &mut State, why: String) -> Vec<Request> {
    let rules = &mut state.rules;
    rules.note = crate::pins::cut(why.clone());
    if rules.owner == MODES {
        // Made from the device modes: no model to ask again, no person
        // to choose; recorded unwritten.
        let mut requests = crate::pins::records(decisions(state));
        requests.extend(chunk_done(state, "refused", &why));
        return requests;
    }
    // The model reads the engine's words (which name a terminal's real
    // functions) while its attempts last.
    if !rules.by_person && rules.attempt < rules.attempts {
        rules.attempt += 1;
        return crate::ask(state, "rules", Phase::Rules);
    }
    // Out of attempts, or the person's rules: what was refused is
    // never offered or written; it stays a finding, named. The rest is
    // checked again without it, and the person sees both. The model is
    // asked no more for this chunk, so the findings stand.
    rules.by_person = false;
    rules.attempt = rules.attempts;
    if mark_refused(rules, &why) > 0 && written_rules(&state.rules).next().is_some() {
        return crate::ask(state, "rule-edit", Phase::Rules);
    }
    if state.rules.ask && !state.rules.rules.is_empty() {
        return to_person(state);
    }
    let mut requests = crate::pins::records(decisions(state));
    requests.extend(chunk_done(state, "refused", &why));
    requests
}

/// Show the person every rule: its page, its cases, and a choice.
fn to_person(state: &mut State) -> Vec<Request> {
    if !state.rules.ask {
        // Rules without a source are not written without the person.
        let mut requests = crate::pins::records(decisions(state));
        requests.extend(chunk_done(
            state,
            "left",
            "no rule had a source to write it by.",
        ));
        return requests;
    }
    // The rules as read, recorded before the person sees them: what the
    // person then changes shows as a changed value.
    let mut requests = crate::pins::records(decisions(state));
    requests.extend(crate::ask(state, "rule-check", Phase::Rules));
    requests
}

/// The person's answer in the rules item: per rule `accept` or `remove`
/// and an edited message; `apply` writes the accepted rules.
pub fn answered_by(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Cell {
        #[serde(default)]
        row: String,
        #[serde(default)]
        column: String,
        #[serde(default)]
        value: String,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Answered {
        #[serde(default)]
        cells: Vec<Cell>,
    }
    state.rules.actor = crate::respondent(actor).into();
    if action != APPLY {
        let mut requests = crate::pins::records(decisions(state));
        let why = format!("{} wrote no rule.", crate::actor_phrase(actor));
        requests.extend(chunk_done(state, "left", &why));
        return requests;
    }
    let answer: Answered = decode!(state, values, "the respondent's answer");
    // A sourced rule stands unless removed; one without a source only
    // when accepted by a person; one refused never.
    for rule in &mut state.rules.rules {
        rule.accepted = rule.sourced() && rule.refused.is_empty();
    }
    for cell in &answer.cells {
        let Some(at) = state
            .rules
            .rules
            .iter()
            .position(|r| r.label == cell.row && r.refused.is_empty())
        else {
            continue;
        };
        let template = state
            .rules
            .templates
            .get(&state.rules.rules[at].row.template)
            .cloned()
            .unwrap_or_default();
        let rule = &mut state.rules.rules[at];
        match (cell.column.as_str(), cell.value.trim()) {
            ("choice", ACCEPT) => {
                // Agents cannot accept an unsourced rule that failed page verification.
                if !rule.sourced() && crate::is_agent(actor) {
                    continue;
                }
                // Accepting a rule that stands anyway changes nothing.
                rule.touched |= !rule.sourced();
                rule.accepted = true;
            }
            ("choice", REMOVE) => {
                rule.touched = true;
                rule.accepted = false;
            }
            ("message", message)
                if !message.is_empty()
                    && message.len() <= MAX_MESSAGE
                    && message != rule.row.message.trim() =>
            {
                rule.touched = true;
                rule.row.message = message.to_string();
                rule.script = fill(&template, &rule.row);
            }
            _ => {}
        }
    }
    state.rules.by_person = true;
    if !state.rules.rules.iter().any(|r| r.accepted) {
        let mut requests = crate::pins::records(decisions(state));
        let why = format!("{} accepted no rule.", crate::actor_phrase(actor));
        requests.extend(chunk_done(state, "left", &why));
        return requests;
    }
    crate::ask(state, "rule-edit", Phase::Rules)
}

/// The item's data: each rule with its page, its cases and the choice.
fn check_data(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row<'a> {
        rule: &'a str,
        names: String,
        source: String,
        cases: String,
        message: &'a str,
        choice: &'static str,
        state: &'static str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Check<'a> {
        rows: Vec<Row<'a>>,
        source: Evidence,
        summary: &'a str,
        title: &'a str,
    }
    let rules = &state.rules;
    let first = rules.rules.iter().find(|r| r.sourced());
    // The refused rules, named first: they are not offered.
    let refused: Vec<&str> = rules
        .rules
        .iter()
        .filter(|r| !r.refused.is_empty())
        .map(|r| r.label.as_str())
        .collect();
    let summary = if refused.is_empty() {
        rules.note.clone()
    } else {
        crate::pins::cut(format!(
            "Not written, refused: {}. {}",
            refused.join(", "),
            rules.note
        ))
    };
    json(&Check {
        rows: rules
            .rules
            .iter()
            .map(|r| Row {
                rule: &r.label,
                names: format!("{} · {}", r.row.pins.join(", "), r.row.functions.join(", ")),
                source: if r.sourced() {
                    format!("page {}", r.row.page)
                } else {
                    "person, no source".into()
                },
                cases: if !r.refused.is_empty() {
                    format!("refused: {}", r.refused)
                } else if r.negative.is_empty() {
                    String::new()
                } else {
                    format!("nothing selected: {}; used: {}", r.negative, r.positive)
                },
                message: &r.row.message,
                choice: if !r.refused.is_empty() {
                    ""
                } else if r.sourced() || r.accepted {
                    ACCEPT
                } else {
                    ""
                },
                state: if !r.refused.is_empty() {
                    "refused"
                } else if r.sourced() && cases_wrong(state, r).is_none() {
                    "ok"
                } else {
                    "check"
                },
            })
            .collect(),
        source: Evidence {
            source: Source::Document,
            reference: state.pages.document.clone(),
            page: first.map_or(0, |r| r.row.page),
            location: "Pin restrictions".into(),
            quote: first.map_or(String::new(), |r| r.row.quote.clone()),
        },
        summary: &summary,
        title: "The pin rules",
    })
}

/// One decision per rule, as answered.
fn decisions(state: &State) -> Vec<Decision> {
    state
        .rules
        .rules
        .iter()
        .map(|rule| {
            let written = written_rules(&state.rules).any(|r| r.label == rule.label);
            let ok = written && cases_wrong(state, rule).is_none();
            // The respondent's only where they changed it.
            let actor = crate::respondent(&state.rules.actor);
            let by = if rule.touched { actor } else { "model" };
            let mut checks = Vec::new();
            if rule.touched {
                checks.push(verified(actor, true, ""));
            }
            if rule.sourced() {
                checks.push(verified("on-page", true, ""));
            }
            if !rule.negative.is_empty() {
                checks.push(verified("cases", cases_wrong(state, rule).is_none(), ""));
            }
            if !rule.refused.is_empty() {
                checks.push(verified("engine", false, &rule.refused));
            }
            decision(
                &format!("rules/{}", rule.label),
                KIND_RULE,
                format!("Which restriction does {} state?", rule.row.pins.join(", ")),
                answer(
                    &if written {
                        rule.script.clone()
                    } else {
                        "none".into()
                    },
                    by,
                    if !rule.refused.is_empty() {
                        crate::pins::cut(format!("Refused, not written: {}", rule.refused))
                    } else if !rule.mode.is_empty() {
                        crate::pins::cut(format!(
                            "From {}, page {}: {}",
                            rule.mode, rule.row.page, rule.row.quote
                        ))
                    } else if rule.sourced() {
                        format!("Read off page {}: {}", rule.row.page, rule.row.quote)
                    } else {
                        "No page states it.".into()
                    },
                    checks,
                    if ok {
                        Confidence::Medium
                    } else {
                        Confidence::Low
                    },
                ),
                if ok {
                    Status::Settled
                } else {
                    Status::Unverified
                },
            )
        })
        .collect()
}

/// The stage's end: its sentence on the run's summary, then the next
/// stage.
fn finish(state: &mut State, status: &str, why: &str) -> Vec<Request> {
    state.rules.status = status.into();
    state.rules.why = crate::pins::cut(why.to_string());
    let count = state.rules.applied;
    // A refused rule, accepted or not, is named on the summary.
    let refused = (!state.rules.refused.is_empty()).then(|| {
        crate::pins::cut(format!(
            "Refused, not written: {}.",
            state.rules.refused.join("; ")
        ))
    });
    let (stage, reason) = match (status, &refused) {
        (_, Some(refused)) if status != "not reached" => (
            crate::STATUS_OPEN,
            if count > 0 {
                format!("{count} rule(s) applied. {refused}")
            } else {
                refused.clone()
            },
        ),
        _ => match status {
            "applied" => (crate::STATUS_DONE, format!("{count} rule(s) applied.")),
            "none" => (
                crate::STATUS_DONE,
                "The datasheet states no restriction on the pins.".to_string(),
            ),
            "not reached" => (crate::STATUS_NOT_REACHED, why.to_string()),
            _ if count > 0 => (
                crate::STATUS_OPEN,
                format!("{count} rule(s) applied; not written: {why}"),
            ),
            _ => (crate::STATUS_OPEN, format!("Not written: {why}")),
        },
    };
    crate::report(state, Stage::Rules.name(), stage, &reason);
    state.open.clear();
    let mut requests = Vec::new();
    if status == "not reached" {
        // Open, with no answer: the stage did not run.
        requests.push(Request::Record {
            decisions: vec![Decision {
                id: "rules".into(),
                kind: KIND_RULE.into(),
                question: crate::pins::cut(format!(
                    "Which restrictions does the datasheet state on the pins of {}? Not reached: {}",
                    state.part, state.rules.why
                )),
                candidates: Vec::new(),
                answer: None,
                status: Status::Open,
            }],
        });
    }
    requests.extend(crate::next(state, Some(Stage::Rules)));
    requests
}

#[cfg(test)]
mod tests {
    use super::*;

    fn templates() -> BTreeMap<String, Template> {
        let mut map = BTreeMap::new();
        map.insert(
            "strapping".into(),
            Template {
                pins: 1,
                functions: 1,
                trigger: true,
                verdict: "warn".into(),
                script: "let f = function(\"{pin1}\"); if f != \"\" && f != \"{function1}\" { warn(\"{message}\", [\"{pin1}\"]) } else { ok() }".into(),
            },
        );
        map.insert(
            "exclusion".into(),
            Template {
                pins: 2,
                functions: 2,
                trigger: false,
                verdict: "forbid".into(),
                script: "excludes(\"{pin1}.{function1}\", \"{pin2}.{function2}\")".into(),
            },
        );
        map
    }

    fn strapping() -> Row {
        Row {
            template: "strapping".into(),
            pins: vec!["EN".into()],
            functions: vec!["EN".into()],
            trigger: "GPIO3".into(),
            message: "EN selects the \"boot\" mode".into(),
            quote: "EN SELECTS THE BOOT MODE".into(),
            page: 1,
        }
    }

    #[test]
    fn a_template_is_filled_and_its_message_stays_a_string() {
        let t = templates();
        let script = fill(&t["strapping"], &strapping());
        assert_eq!(
            script,
            "let f = function(\"EN\"); if f != \"\" && f != \"EN\" { warn(\"EN selects the \\\"boot\\\" mode\", [\"EN\"]) } else { ok() }"
        );
    }

    #[test]
    fn rows_are_held_to_their_template() {
        let t = templates();
        assert_eq!(shape(&t, &[strapping()]), None);
        let mut row = strapping();
        row.trigger.clear();
        assert!(shape(&t, &[row]).is_some_and(|w| w.contains("trigger")));
        let mut row = strapping();
        row.template = "always".into();
        assert!(shape(&t, &[row]).is_some_and(|w| w.contains("not a template")));
        let mut row = strapping();
        row.pins.push("FB".into());
        assert!(shape(&t, &[row]).is_some());
        let mut row = strapping();
        row.pins = vec!["EN\"); forbid(\"x".into()];
        assert!(shape(&t, &[row]).is_some_and(|w| w.contains("not a pin")));
    }

    #[test]
    fn a_quote_names_what_its_rule_names() {
        let mut pages = BTreeMap::new();
        pages.insert(
            1,
            "PIN NOTES\nEMAC AND LCD SHARE PINS.\nEN SELECTS THE BOOT MODE AT RESET.\n".into(),
        );
        let rule = |row: Row| Rule {
            label: "r".into(),
            row,
            ..Rule::default()
        };
        assert_eq!(unsourced(&rule(strapping()), &pages), None);
        let across = Row {
            template: "exclusion".into(),
            pins: vec!["IO5".into(), "IO6".into()],
            functions: vec!["EMAC_TXD0".into(), "LCD_D0".into()],
            trigger: String::new(),
            message: "EMAC and LCD share pins".into(),
            quote: "EMAC AND LCD SHARE PINS".into(),
            page: 1,
        };
        assert!(unsourced(&rule(across), &pages).is_some_and(|w| w.contains("IO5")));
        let mut elsewhere = strapping();
        elsewhere.quote = "EN IS A STRAPPING PIN".into();
        assert!(unsourced(&rule(elsewhere), &pages).is_some_and(|w| w.contains("not printed")));
    }

    #[test]
    fn names_are_matched_as_printed_words_whatever_the_case() {
        let mut pages = BTreeMap::new();
        pages.insert(
            1,
            "Note: u0txd (on io3) and u0rxd (on io6) cannot be used together.\n".into(),
        );
        let row = Row {
            template: "exclusion".into(),
            pins: vec!["IO3".into(), "IO6".into()],
            functions: vec!["U0TXD".into(), "U0RXD".into()],
            trigger: String::new(),
            message: "m".into(),
            quote: "u0txd (on io3) and u0rxd (on io6) cannot be used together".into(),
            page: 1,
        };
        let rule = Rule {
            label: "r".into(),
            row,
            ..Rule::default()
        };
        assert_eq!(unsourced(&rule, &pages), None);
        // A name inside another word is not printed: IO3 is not in IO36.
        let mut inside = rule.clone();
        inside.row.quote = "u0txd (on io36) and u0rxd (on io6) cannot be used together".into();
        pages.insert(1, inside.row.quote.clone());
        assert!(unsourced(&inside, &pages).is_some_and(|w| w.contains("IO3")));
    }

    #[test]
    fn the_page_sections_are_by_page() {
        let pages = sections("=== page 1 ===\nA\n=== page 4 ===\nB\nC\n");
        assert_eq!(pages.get(&4).map(String::as_str), Some("B\nC\n"));
        assert_eq!(pages.get(&1).map(String::as_str), Some("A\n"));
    }

    #[test]
    fn rule_edit_params_emit_nested_v02_schema() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.pin_doc = "pin_1".into();
        state.rules.written = vec!["old_rule".into()];
        let params = edit_params(&state);
        assert!(params.contains(r#""doc":{"handle":"pin_1"}"#), "{params}");
        assert!(
            params.contains(r#""rules":{"remove":["old_rule"],"upsert":[]}"#),
            "{params}"
        );
        Ok(())
    }

    #[test]
    fn from_modes_retains_single_function_strap_and_consolidates_multi_mode_strapping()
    -> Result<(), String> {
        use crate::devmodes::{Mode, Passages};
        use crate::pins::Pin;
        let mut state = crate::tests::started("GEN-MCU")?;
        state.rules.templates = templates();
        state.devices.held = true;
        state.devices.modes = vec![
            // Single-function strapping pin (only GPIO46, no alternate functions):
            // must be RETAINED (never silently dropped!).
            Mode {
                mode: "SPI Boot".into(),
                kind: crate::devmodes::STRAPPING.into(),
                pin: "IO46".into(),
                state: crate::devmodes::LOW.into(),
                printed: "0".into(),
                quote: Passages(vec!["SPI Boot: IO46 0".into()]),
                page: 10,
            },
            Mode {
                mode: "SPI Boot".into(),
                kind: crate::devmodes::STRAPPING.into(),
                pin: "IO0".into(),
                state: crate::devmodes::HIGH.into(),
                printed: "1".into(),
                quote: Passages(vec!["SPI Boot: IO0 1".into()]),
                page: 10,
            },
            // Second mutually exclusive mode on IO0 (low instead of high):
            // must consolidate into ONE mode-dependent rule on IO0, NOT two conflicting rules!
            Mode {
                mode: "Download Boot".into(),
                kind: crate::devmodes::STRAPPING.into(),
                pin: "IO0".into(),
                state: crate::devmodes::LOW.into(),
                printed: "0".into(),
                quote: Passages(vec!["Download Boot: IO0 0".into()]),
                page: 10,
            },
        ];
        // IO46 has 1 function; IO0 has 2 functions.
        state.devices.pins = vec![
            Pin {
                at: 1,
                row: "r46".into(),
                name: "IO46".into(),
                functions: vec!["GPIO46".into()],
                default: Some("GPIO46".into()),
            },
            Pin {
                at: 2,
                row: "r0".into(),
                name: "IO0".into(),
                functions: vec!["GPIO0".into(), "CLK_OUT".into()],
                default: Some("GPIO0".into()),
            },
        ];

        let built = from_modes(&state);
        assert_eq!(
            built.len(),
            2,
            "expected 1 rule for IO46 + 1 consolidated rule for IO0: {built:?}"
        );

        let io46 = built
            .iter()
            .find(|r| r.row.pins == vec!["IO46".to_string()])
            .ok_or("single-function strapping pin IO46 must be retained")?;
        assert!(
            io46.script.contains(r#"option("IO46", "pull")"#)
                && io46.script.contains(r#"option("IO46", "initial")"#),
            "single-function strapping pin should check pull/initial options: {}",
            io46.script
        );
        assert!(!needs_positive_case(io46));

        let io0_rules: Vec<&Rule> = built
            .iter()
            .filter(|r| r.row.pins == vec!["IO0".to_string()])
            .collect();
        assert_eq!(
            io0_rules.len(),
            1,
            "mutually exclusive boot modes on IO0 must consolidate into 1 mode-dependent rule: {io0_rules:?}"
        );
        assert!(
            io0_rules[0].row.message.contains("SPI Boot")
                && io0_rules[0].row.message.contains("Download Boot"),
            "consolidated message must name all boot modes: {}",
            io0_rules[0].row.message
        );
        assert!(
            io0_rules[0].row.message.contains("mode-dependent"),
            "consolidated message should note mode-dependent semantics: {}",
            io0_rules[0].row.message
        );
        Ok(())
    }
}
