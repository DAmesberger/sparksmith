//! Step 3 of the flow, the device modes (`docs/design/decision-engine.md`
//! §7.1): the modes the datasheet describes (boot or strapping modes, a
//! debug mode) and the state each pin takes in each. It runs after the
//! pins' defaults; with pins that were not applied it is not reached, and
//! says so.
//!
//! The model reads the pin table's page and the pages the outlines give
//! for the modes, and answers typed rows: the mode, its kind (`strapping`:
//! the pin's level at reset selects the mode; `debug`: the pin carries a
//! debug function in it), the pin, the state or function it takes, and the
//! words and page that state it. Every row is then held, before anything
//! is written:
//!
//! - the pin is one the pin table gives;
//! - the quote is printed on the page it cites and names the pin and the
//!   state as whole words, and the mode is printed on that page;
//! - a debug function is one of the pin's functions;
//! - a tied state the pin table does not list is added to the pin as a
//!   function of its own (`assist.pinout_edit`'s `functions`), so the
//!   designer can choose the mode; the engine refuses a pin that is not
//!   there or a function it has;
//! - the preview of the document with them breaks no rule and no default.
//!
//! A refusal goes back to the model in the checker's words while the
//! policy allows; then what this step added is taken out again and the
//! modes stay open, with why. Each row held is a `pin.mode` decision; the
//! pin rules take their strapping and debug rules from these and nowhere
//! else ([`crate::rules`]).
use crate::{Phase, Request, Stage, State, answer, decision, json, text_map, verified, written};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Candidate, Confidence, Decision, Evidence, Refusal, Source, Status, limits,
};

/// The decision kind of one pin's state in one mode, as the manifest
/// declares it.
pub const KIND_MODE: &str = "pin.mode";
/// The prompt and schema of the model's reading.
pub const PROMPT: &str = "device-modes";
/// The kinds of mode row, each the name of the rule template it gives.
pub const STRAPPING: &str = "strapping";
pub const DEBUG: &str = "debug";
pub const KINDS: [&str; 2] = [STRAPPING, DEBUG];
/// A tied state added as a function: the pin is read at reset.
const TIED_DIRECTION: &str = "input";
const TIED_SIGNAL: &str = "digital";

/// One pin's state in one mode, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Mode {
    pub mode: String,
    pub kind: String,
    pub pin: String,
    pub state: String,
    pub quote: String,
    pub page: u32,
}

impl Mode {
    /// Its decision's id: `pin/<pin>/mode/<mode>`, the mode's letters and
    /// digits kept, the rest as `_`.
    pub fn id(&self) -> String {
        let slug: String = self
            .mode
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("pin/{}/mode/{slug}", self.pin.trim())
    }
}

/// A function this step added to a row of the working pinout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Added {
    pub row: String,
    pub label: String,
}

/// The step's own state ([`State::devices`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Work {
    /// How often the model is asked (the policy's `attempts`), and the
    /// attempts made.
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub attempt: u32,
    /// Why the last answer was refused, for the next request.
    #[serde(default)]
    pub note: String,
    /// The pins of the chunk in hand, read from the working pinout
    /// (`assist.pinout_rows`): a mode row names one of them.
    #[serde(default)]
    pub pins: Vec<crate::pins::Pin>,
    /// The handle of the read pages' text.
    #[serde(default)]
    pub text: String,
    /// The modes as read; once held, as written.
    #[serde(default)]
    pub modes: Vec<Mode>,
    /// The functions this step added to the working pinout.
    #[serde(default)]
    pub added: Vec<Added>,
    /// The modes in hand are held and applied: their rules are made.
    #[serde(default)]
    pub held: bool,
    /// The chunk of pin-table rows in hand (its first row and how many it
    /// spans) and how many the next may span, measured on this one.
    #[serde(default)]
    pub from: u32,
    #[serde(default)]
    pub per: u32,
    #[serde(default)]
    pub next_per: u32,
    /// Over the chunks so far: the pin states held, the tied states added,
    /// and the chunks left open, with the last one's why.
    #[serde(default)]
    pub read: u32,
    #[serde(default)]
    pub tied: u32,
    #[serde(default)]
    pub open: u32,
    #[serde(default)]
    pub why: String,
    /// The modes in hand (their ids) whose quote does not name the pin,
    /// though their page does (a table row under a column that names
    /// it): written, but left for the person to confirm.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_named: Vec<String>,
}

/// The pins are written and their defaults decided: on to the modes, or
/// past them with why when the pins were not applied.
pub fn start(state: &mut State) -> Vec<Request> {
    let work = &mut state.devices;
    work.attempt = 1;
    work.note.clear();
    work.from = 1;
    work.per = crate::pins::CHUNK;
    work.next_per = work.per;
    work.read = 0;
    work.tied = 0;
    work.open = 0;
    work.why.clear();
    if state.pins != "applied" || state.pin_doc.is_empty() {
        let why = "the pins were not applied to the made part's draft";
        let requests = vec![Request::Record {
            decisions: vec![open_all(state, &format!("Not reached: {why}."))],
        }];
        return handed_on(
            state,
            requests,
            crate::STATUS_NOT_REACHED,
            &format!("Not reached: {why}."),
        );
    }
    crate::ask(state, "dev-text", Phase::Devices)
}

/// `pin/modes`, open and unanswered, with why.
fn open_all(state: &State, why: &str) -> Decision {
    Decision {
        id: "pin/modes".into(),
        kind: KIND_MODE.into(),
        question: crate::pins::cut(format!("{} {why}", question(state))),
        candidates: Vec::new(),
        answer: None,
        status: Status::Open,
    }
}

fn question(state: &State) -> String {
    format!(
        "Which modes does {} have, and what does each pin take in each?",
        state.part
    )
}

/// The pages read: every page of the pin table (a table that runs on keeps
/// its notes on its last) and those the outlines give for the modes, each
/// once, as the document-text entry takes them.
pub fn pages(state: &State) -> Vec<u32> {
    let mut pages = state.pages.pin_page_list();
    pages.extend(state.pages.modes.iter().copied());
    pages.sort_unstable();
    pages.dedup();
    pages.retain(|p| *p > 0);
    pages
}

fn page_list(state: &State) -> String {
    pages(state)
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rows of the chunk in hand, 1-based and inclusive.
fn span(state: &State) -> (u32, u32) {
    crate::pins::span_of(state.devices.from, state.devices.per, state.terminals)
}

/// The pin of the chunk in hand named `name`.
fn pin<'s>(state: &'s State, name: &str) -> Option<&'s crate::pins::Pin> {
    state.devices.pins.iter().find(|p| p.name == name.trim())
}

/// The function pin `name` of the chunk in hand takes with nothing
/// selected: its default (which only the pins' defaults write), or its
/// only function.
pub fn default_of<'s>(state: &'s State, name: &str) -> Option<&'s str> {
    pin(state, name).and_then(crate::pins::Pin::implicit)
}

/// The request for `what`, a `dev-*` step.
pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let call = |entry: &str, params: String, want: &[&str]| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    let work = &state.devices;
    Some(match what {
        "dev-pins" => {
            let (from, to) = span(state);
            crate::pins::rows_call(state, id, from, to)
        }
        "dev-text" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", page_list(state)),
            ]),
            &[],
        ),
        "dev-read" => Request::Model {
            id,
            prompt: PROMPT.into(),
            values: text_map(&[
                ("attempt", work.attempt.to_string()),
                ("note", work.note.clone()),
                ("part", state.part.clone()),
                ("pages", page_list(state)),
                ("from", span(state).0.to_string()),
                ("to", span(state).1.to_string()),
            ]),
            context: vec![work.text.clone()],
            schema: PROMPT.into(),
            tools: Vec::new(),
            samples: 1,
        },
        "dev-cite" => Request::Data {
            id,
            file: work.text.clone(),
            want: vec!["/text".into()],
        },
        "dev-edit" | "dev-clear" => call(
            "assist.pinout_edit",
            edit_params(state, what == "dev-clear"),
            &["/handle"],
        ),
        "dev-preview" => {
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
        "dev-apply" => {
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

/// The tied states the modes name that the pin table does not list, each
/// pin and state once: what the working pinout must hold.
fn tied(state: &State) -> Vec<Added> {
    let mut out: Vec<Added> = Vec::new();
    for mode in &state.devices.modes {
        if mode.kind != STRAPPING {
            continue;
        }
        let Some(pin) = pin(state, &mode.pin) else {
            continue;
        };
        let label = mode.state.trim();
        let listed = pin.functions.iter().any(|l| l == label);
        let row = pin.row.clone();
        if !listed && !out.iter().any(|a| a.row == row && a.label == label) {
            out.push(Added {
                row,
                label: label.to_string(),
            });
        }
    }
    out
}

/// `assist.pinout_edit` adding the tied states not yet added and taking
/// out those added before that no row names now; for `clear`, taking out
/// all this step added.
fn edit_params(state: &State, clear: bool) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Function<'a> {
        label: &'a str,
        direction: &'static str,
        signal: &'static str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Add<'a> {
        row: &'a str,
        function: Function<'a>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Take<'a> {
        row: &'a str,
        label: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Patch<'a> {
        row: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        default: Option<&'a str>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Edit<'a> {
        handle: &'a str,
        functions: Vec<Add<'a>>,
        remove_functions: Vec<Take<'a>>,
        defaults: Vec<Patch<'a>>,
    }
    let wanted = if clear { Vec::new() } else { tied(state) };
    let added = &state.devices.added;
    let functions = wanted
        .iter()
        .filter(|w| !added.contains(w))
        .map(|w| Add {
            row: &w.row,
            function: Function {
                label: &w.label,
                direction: TIED_DIRECTION,
                signal: TIED_SIGNAL,
            },
        })
        .collect();
    let remove_functions = added
        .iter()
        .filter(|a| !wanted.contains(a))
        .map(|a| Take {
            row: &a.row,
            label: &a.label,
        })
        .collect();
    // A pin with one function always takes it; with a tied state beside
    // it, that function is made its default (as the pins are written), so
    // nothing changes for a design that does not choose the mode. Without
    // the tied state again, the default goes with it.
    let only = |row: &str| -> Option<&str> {
        state
            .devices
            .pins
            .iter()
            .find(|p| p.row == row)
            .and_then(|p| match p.functions.as_slice() {
                [only] => Some(only.as_str()),
                _ => None,
            })
    };
    let mut defaults: Vec<Patch<'_>> = Vec::new();
    for a in wanted.iter().chain(added.iter()) {
        let kept = wanted.iter().any(|w| w.row == a.row);
        if let Some(function) = only(&a.row)
            && !state.modes.written.contains(&a.row)
            && !defaults.iter().any(|d| d.row == a.row)
        {
            defaults.push(Patch {
                row: &a.row,
                default: kept.then_some(function),
            });
        }
    }
    json(&Edit {
        handle: &state.pin_doc,
        functions,
        remove_functions,
        defaults,
    })
}

/// The function of a pin of the chunk that the pin table gives one.
fn only_function<'s>(state: &'s State, name: &str) -> Option<&'s str> {
    match pin(state, name).map(|p| p.functions.as_slice()) {
        Some([only]) => Some(only.as_str()),
        _ => None,
    }
}

/// The model's rows, read: their shape first, then each held to its page.
pub fn modelled(
    state: &mut State,
    answers: &[String],
    handles: &[String],
    said: String,
) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        modes: Vec<Mode>,
    }
    let text = answers.first().filter(|text| !text.is_empty());
    if text.is_none() && !handles.is_empty() {
        // Larger than an answer the run can read: the chunk is halved.
        return too_large(state, "is larger than an answer the run can read");
    }
    let Some(read) =
        text.and_then(|text| codec::read::<Read>(text.as_bytes(), limits::EVENT_BYTES).ok())
    else {
        return again(state, said);
    };
    if let Some(why) = shape(&read.modes) {
        return again(state, why);
    }
    let (from, to) = span(state);
    if let Some(why) = outside(state, &read.modes, from, to) {
        return again(state, why);
    }
    let held = json(&read.modes).len();
    if held > crate::rules::HELD_BYTES {
        return too_large(state, "holds more than the run can keep at once");
    }
    let rows = usize::try_from(to.saturating_sub(from) + 1).unwrap_or(1);
    state.devices.next_per = crate::pins::fit(
        rows,
        &[
            (text.map_or(0, String::len), limits::EVENT_BYTES),
            (held, crate::rules::HELD_BYTES),
            (json(&state.devices.pins).len(), crate::pins::PINS_BYTES),
        ],
    );
    if read.modes.is_empty() {
        // These rows take no mode: on to the next.
        state.devices.modes.clear();
        return advance(state);
    }
    state.devices.modes = read.modes;
    crate::ask(state, "dev-cite", Phase::Devices)
}

/// Why the rows do not belong to the chunk of rows `from` to `to` (their
/// pins are not among its pins, as the working pinout gives them); None
/// when they all do.
fn outside(state: &State, modes: &[Mode], from: u32, to: u32) -> Option<String> {
    let wrong: Vec<String> = modes
        .iter()
        .filter(|mode| pin(state, &mode.pin).is_none())
        .map(|mode| format!("{} in {}", mode.pin.trim(), mode.mode))
        .collect();
    (!wrong.is_empty()).then(|| {
        format!(
            "Give only the pins in rows {from} to {to} of the pin table, named as it names them: {} is not one of them.",
            wrong.join("; ")
        )
    })
}

/// The chunk in hand is too large for the wire (`what`): asked again over
/// half its rows. A single row that does not fit is left open, with why.
fn too_large(state: &mut State, what: &str) -> Vec<Request> {
    let (from, to) = span(state);
    let rows = to.saturating_sub(from) + 1;
    if rows > 1 {
        let work = &mut state.devices;
        work.per = (rows / 2).max(1);
        work.next_per = work.per;
        work.attempt = 1;
        work.note.clear();
        return crate::ask(state, "dev-pins", Phase::Devices);
    }
    give_up(state, &format!("the modes of row {from} alone {what}."))
}

/// The chunk's mode rules are applied or recorded ([`rules::mode_rules`]):
/// on to the next chunk.
pub fn rules_done(state: &mut State) -> Vec<Request> {
    advance(state)
}

/// On from the chunk in hand: the next chunk's rows, or the stage's end.
fn advance(state: &mut State) -> Vec<Request> {
    let (_, to) = span(state);
    let work = &mut state.devices;
    work.modes.clear();
    work.added.clear();
    work.held = false;
    if to < state.terminals {
        work.from = to + 1;
        work.per = work.next_per.max(1);
        work.attempt = 1;
        work.note.clear();
        return crate::ask(state, "dev-pins", Phase::Devices);
    }
    if work.read == 0 && work.open == 0 {
        // The datasheet states no mode: nothing to write, which is the
        // model's word for it and no more.
        let none = decision(
            "pin/modes",
            KIND_MODE,
            crate::pins::cut(question(state)),
            answer(
                "none stated",
                "model",
                crate::pins::cut(format!(
                    "Pages {} state no mode that a pin selects or takes.",
                    page_list(state)
                )),
                Vec::new(),
                Confidence::Low,
            ),
            Status::Unverified,
        );
        return handed_on(
            state,
            vec![Request::Record {
                decisions: vec![none],
            }],
            crate::STATUS_DONE,
            "The datasheet states no device mode.",
        );
    }
    let (read, tied, open) = (work.read, work.tied, work.open);
    let why = crate::pins::cut(work.why.clone());
    if open == 0 {
        handed_on(
            state,
            Vec::new(),
            crate::STATUS_DONE,
            &format!("{read} pin state(s) read; {tied} tied state(s) added as functions."),
        )
    } else {
        handed_on(
            state,
            Vec::new(),
            crate::STATUS_OPEN,
            &format!(
                "{read} pin state(s) read; {tied} tied state(s) added as functions; not written: {why}"
            ),
        )
    }
}

/// What is wrong with the rows' shape, in words for the model; None when
/// nothing.
pub fn shape(modes: &[Mode]) -> Option<String> {
    for (at, mode) in modes.iter().enumerate() {
        let n = at + 1;
        if !KINDS.contains(&mode.kind.as_str()) {
            return Some(format!(
                "Row {n}: \"{}\" is not a kind; give {}.",
                mode.kind,
                KINDS.join(" or ")
            ));
        }
        if [&mode.mode, &mode.pin, &mode.state, &mode.quote]
            .iter()
            .any(|text| text.trim().is_empty())
            || mode.page == 0
        {
            return Some(format!(
                "Row {n}: give the mode, the pin, its state, and the words and page that state it."
            ));
        }
        if let Some(bad) = [&mode.pin, &mode.state]
            .into_iter()
            .find(|name| !crate::rules::plain(name))
        {
            return Some(format!(
                "Row {n}: \"{bad}\" is not a name as the datasheet prints it."
            ));
        }
        if modes[..at].iter().any(|m| m.id() == mode.id()) {
            return Some(format!(
                "Row {n}: {} in {} is given twice. Give each pin once per mode.",
                mode.pin, mode.mode
            ));
        }
    }
    None
}

/// Whether `text` names `pin` as words of their own: by its name in the pin
/// table, or by one of its functions' labels (a boot-mode table says
/// GPIO36 for the pin the pin table calls IO36).
fn named_in(text: &str, pin: &crate::pins::Pin) -> bool {
    crate::modes::stated(text, &pin.name)
        || pin
            .functions
            .iter()
            .any(|label| crate::modes::stated(text, label))
}

/// The modes held only by their page naming the pin (the quote, a table
/// row, does not): their ids, written but left for the person.
pub fn header_named(state: &State, pages: &BTreeMap<u32, String>) -> Vec<String> {
    state
        .devices
        .modes
        .iter()
        .filter(|mode| {
            crate::devmodes::pin(state, mode.pin.trim()).is_some_and(|held| {
                !named_in(&mode.quote, held)
                    && pages
                        .get(&mode.page)
                        .is_some_and(|page| named_in(page, held))
            })
        })
        .map(Mode::id)
        .collect()
}

/// Why the rows do not hold on the pages read, in words for the model;
/// None when they do.
pub fn unheld(state: &State, pages: &BTreeMap<u32, String>) -> Option<String> {
    let read = page_list(state);
    let mut why = Vec::new();
    for mode in &state.devices.modes {
        let pin = mode.pin.trim();
        let Some(held) = crate::devmodes::pin(state, pin) else {
            why.push(format!("{pin} is not a pin name the pin table gives."));
            continue;
        };
        let Some(page) = pages.get(&mode.page) else {
            why.push(format!(
                "{pin} in {}: page {} was not read; give one of pages {read}.",
                mode.mode, mode.page
            ));
            continue;
        };
        if !written(page, &mode.quote) {
            why.push(format!(
                "{pin} in {}: the quote is not printed on page {}.",
                mode.mode, mode.page
            ));
        } else if !crate::modes::stated(&mode.quote, &mode.state) {
            why.push(format!(
                "{pin} in {}: the quote does not give the state {} as a word of its own.",
                mode.mode, mode.state
            ));
        } else if !named_in(&mode.quote, held) && !named_in(page, held) {
            // The pin may be named by its name or by any of its functions
            // (IO36 as GPIO36, IO54 as MTDO), in the quote or, for a table
            // row under a column that names it, on its page.
            why.push(format!(
                "{pin} in {}: neither the quote nor page {} names {pin} or one of its functions ({}).",
                mode.mode,
                mode.page,
                held.functions.join(", ")
            ));
        } else if !crate::modes::stated(page, &mode.mode) {
            why.push(format!(
                "The mode {} is not printed on page {}.",
                mode.mode, mode.page
            ));
        }
        if mode.kind == DEBUG && !held.functions.iter().any(|l| l == mode.state.trim()) {
            why.push(format!(
                "{pin} in {}: {} is not one of its functions ({}); a debug row names the function the pin carries.",
                mode.mode,
                mode.state,
                held.functions.join(", ")
            ));
        }
    }
    (!why.is_empty()).then(|| why.join(" "))
}

/// A call or a data read answered.
pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<Refusal>,
) -> Vec<Request> {
    match (what, refusal) {
        ("dev-text", None) => {
            state.devices.text = handle;
            crate::ask(state, "dev-pins", Phase::Devices)
        }
        ("dev-pins", None) => {
            let pins = match crate::pins::rows_read(view) {
                Ok(pins) => pins,
                Err(why) => return crate::unreadable(state, why),
            };
            if let Some(per) = crate::pins::pins_fit(&pins) {
                // More than the state keeps at once: fewer rows a chunk.
                state.devices.per = per;
                state.devices.next_per = per;
                return crate::ask(state, "dev-pins", Phase::Devices);
            }
            state.devices.pins = pins;
            crate::ask(state, "dev-read", Phase::Devices)
        }
        ("dev-pins", Some(refusal)) => give_up(
            state,
            &format!("the pins could not be read: {}", refusal.message),
        ),
        ("dev-text", Some(refusal)) => give_up(
            state,
            &format!("the pages could not be read: {}", refusal.message),
        ),
        ("dev-cite", refusal) => {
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
            let pages = crate::rules::sections(&page.text);
            state.devices.header_named = header_named(state, &pages);
            match unheld(state, &pages) {
                Some(why) => again(state, why),
                None if tied(state).is_empty() && state.devices.added.is_empty() => {
                    // Nothing to add: the pin table lists every state.
                    settled(state)
                }
                None => crate::ask(state, "dev-edit", Phase::Devices),
            }
        }
        ("dev-edit", Some(refusal)) => again(
            state,
            format!(
                "The engine refused the tied states: {}. Name each pin as the pin table gives it.",
                refusal.message
            ),
        ),
        ("dev-edit", None) => {
            state.devices.added = tied(state);
            crate::ask(state, "dev-preview", Phase::Devices)
        }
        ("dev-preview", Some(refusal)) => give_up(
            state,
            &format!("the preview was refused: {}", refusal.message),
        ),
        ("dev-preview", None) => {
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
            let found: Found = decode!(state, view, "the engine's reply");
            let broken: Vec<String> = found
                .findings
                .into_iter()
                .filter(|f| crate::modes::BROKEN.contains(&f.code.as_str()))
                .map(|f| f.message)
                .collect();
            if broken.is_empty() {
                crate::ask(state, "dev-apply", Phase::Devices)
            } else {
                again(
                    state,
                    format!(
                        "With these states the part breaks its own rules: {}",
                        broken.join(" ")
                    ),
                )
            }
        }
        ("dev-apply", Some(refusal)) => give_up(
            state,
            &format!("the import was refused: {}", refusal.message),
        ),
        ("dev-apply", None) => settled(state),
        ("dev-clear", _) => {
            state.devices.added.clear();
            unsettled(state)
        }
        _ => Vec::new(),
    }
}

/// A refusal: back to the model with why while the policy allows, else
/// nothing stays written.
fn again(state: &mut State, why: String) -> Vec<Request> {
    state.devices.note = crate::pins::cut(why.clone());
    if state.devices.attempt < state.devices.attempts {
        state.devices.attempt += 1;
        crate::ask(state, "dev-read", Phase::Devices)
    } else {
        give_up(state, &why)
    }
}

/// Nothing is written: what this step added is taken out first.
fn give_up(state: &mut State, why: &str) -> Vec<Request> {
    state.devices.note = crate::pins::cut(why.to_string());
    if state.devices.added.is_empty() {
        unsettled(state)
    } else {
        crate::ask(state, "dev-clear", Phase::Devices)
    }
}

/// The modes stay open with why, and the run goes on.
fn unsettled(state: &mut State) -> Vec<Request> {
    let why = state.devices.note.clone();
    let open = if state.devices.modes.is_empty() {
        vec![open_all(state, &format!("Not written: {why}"))]
    } else {
        decisions(state, false, &why)
    };
    let mut requests = crate::pins::records(open);
    if state.devices.text.is_empty() {
        // The pages were not read: no chunk can be.
        requests.extend(handed_on(
            state,
            Vec::new(),
            crate::STATUS_OPEN,
            &format!("Not written: {why}"),
        ));
        return requests;
    }
    let work = &mut state.devices;
    work.open = work.open.saturating_add(1);
    work.why = why;
    requests.extend(advance(state));
    requests
}

/// The modes are held and the tied states applied: record them and hand
/// on.
fn settled(state: &mut State) -> Vec<Request> {
    state.devices.held = true;
    let made = decisions(state, true, "");
    let mut requests = crate::pins::records(made);
    let work = &mut state.devices;
    work.read = work
        .read
        .saturating_add(u32::try_from(work.modes.len()).unwrap_or(u32::MAX));
    work.tied = work
        .tied
        .saturating_add(u32::try_from(work.added.len()).unwrap_or(u32::MAX));
    // The chunk's strapping and debug rules, made from these decisions.
    requests.extend(crate::rules::mode_rules(state));
    requests
}

/// Report the stage, then the next.
fn handed_on(
    state: &mut State,
    mut requests: Vec<Request>,
    status: &str,
    reason: &str,
) -> Vec<Request> {
    crate::report(state, Stage::Devices.name(), status, reason);
    requests.extend(crate::next(state, Some(Stage::Devices)));
    requests
}

/// `pin/<pin>/mode/<mode>` for each row: held, settled with its page;
/// else open, unanswered, with what was read as the candidate.
fn decisions(state: &State, held: bool, note: &str) -> Vec<Decision> {
    state
        .devices
        .modes
        .iter()
        .map(|mode| {
            let added = pin(state, &mode.pin).is_some_and(|p| {
                state
                    .devices
                    .added
                    .iter()
                    .any(|a| a.label == mode.state.trim() && a.row == p.row)
            });
            let kept = only_function(state, &mode.pin).filter(|_| added);
            let why = if let Some(kept) = kept {
                format!(
                    "Page {} states it: {}. The pin table does not list {}: added as a function of {}, which keeps {kept}, its only function before, as its default.",
                    mode.page, mode.quote, mode.state, mode.pin
                )
            } else if added {
                format!(
                    "Page {} states it: {}. The pin table does not list {}: added as a function of {}.",
                    mode.page, mode.quote, mode.state, mode.pin
                )
            } else {
                format!("Page {} states it: {}", mode.page, mode.quote)
            };
            let question = if held {
                format!(
                    "What does {} take in the {} mode of {}?",
                    mode.pin, mode.mode, state.part
                )
            } else {
                format!(
                    "What does {} take in the {} mode of {}? Not written: {note}",
                    mode.pin, mode.mode, state.part
                )
            };
            // Held only by its page naming the pin (a table row under a
            // column that names it): written, for the person to confirm.
            let by_page = state.devices.header_named.contains(&mode.id());
            let mut made = decision(
                &mode.id(),
                KIND_MODE,
                crate::pins::cut(question),
                answer(
                    mode.state.trim(),
                    "model",
                    crate::pins::cut(why),
                    vec![
                        verified("on-page", true, ""),
                        verified(
                            "pin-in-quote",
                            !by_page,
                            if by_page {
                                "the quote does not name the pin; its page does (a table's column)"
                            } else {
                                ""
                            },
                        ),
                        verified("is-a-pin", true, ""),
                        verified("rules-hold", true, ""),
                    ],
                    if by_page {
                        Confidence::Low
                    } else {
                        Confidence::Medium
                    },
                ),
                match (held, by_page) {
                    (true, false) => Status::Settled,
                    (true, true) => Status::Unverified,
                    (false, _) => Status::Open,
                },
            );
            if !held {
                made.answer = None;
            }
            made.candidates = vec![Candidate {
                value: mode.state.trim().to_string(),
                title: crate::pins::cut(format!("{} in {} ({})", mode.pin, mode.mode, mode.kind)),
                evidence: vec![Evidence {
                    source: Source::Document,
                    reference: state.pages.document.clone(),
                    page: mode.page,
                    location: "device modes".into(),
                    quote: crate::pins::cut(mode.quote.clone()),
                }],
            }];
            made
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(kind: &str, pin: &str, state: &str) -> Mode {
        Mode {
            mode: "Download Boot".into(),
            kind: kind.into(),
            pin: pin.into(),
            state: state.into(),
            quote: format!("{pin} {state} Download Boot"),
            page: 3,
        }
    }

    #[test]
    fn a_row_needs_a_kind_its_fields_and_one_place_per_pin_and_mode() {
        assert_eq!(shape(&[mode("strapping", "IO0", "low")]), None);
        assert!(shape(&[mode("boot", "IO0", "low")]).is_some_and(|w| w.contains("not a kind")));
        let mut no_page = mode("strapping", "IO0", "low");
        no_page.page = 0;
        assert!(shape(&[no_page]).is_some_and(|w| w.contains("give the mode")));
        assert!(
            shape(&[
                mode("strapping", "IO0", "low"),
                mode("strapping", "IO0", "high")
            ])
            .is_some_and(|w| w.contains("given twice"))
        );
        assert_eq!(
            mode("debug", "IO0", "MTCK").id(),
            "pin/IO0/mode/download_boot"
        );
    }
}
