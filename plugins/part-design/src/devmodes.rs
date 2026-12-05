//! Step 3 of the flow, the device modes (`docs/design/decision-engine.md`
//! §7.1): the modes the datasheet describes (boot or strapping modes, a
//! debug mode) and the state each pin takes in each. It runs after the
//! pins' defaults; with pins that were not applied it is not reached, and
//! says so.
//!
//! The model reads the pin table's page and the pages the outlines give
//! for the modes, and answers typed rows: the mode, its kind (`strapping`:
//! the pin's level at reset selects the mode; `debug`: the pin carries a
//! debug function in it), the pin, its state, typed, and the words and
//! page that state it. A strapping state is a level, `high` or `low`, or
//! `dont-care` (the mode does not read the pin); a debug state is one of
//! the pin's own functions. The state as printed (`1`, `Any value`) is
//! kept beside it. Each row is held on its own, before anything is
//! written:
//!
//! - the pin is one the pin table gives;
//! - every passage of the quote is printed on the page it cites; the
//!   state as printed and the pin are words of the passages (or the pin
//!   is named on the page, for a table row under its column), and the
//!   mode is printed on that page;
//! - a debug function is one of the pin's functions.
//!
//! Nothing is added to the pin: a level is not a function. A row that does
//! not hold goes back to the model with why while its attempts last, then
//! stays open, with why ([`crate::rows`]). Each row held is a `pin.mode` decision; the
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
/// The states of a strapping row: the level the mode needs, or none (the
/// mode does not read the pin).
pub const HIGH: &str = "high";
pub const LOW: &str = "low";
pub const DONT_CARE: &str = "dont-care";
pub const LEVELS: [&str; 3] = [HIGH, LOW, DONT_CARE];

/// One pin's state in one mode, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Mode {
    pub mode: String,
    pub kind: String,
    pub pin: String,
    /// Typed: for strapping, one of [`LEVELS`]; for debug, one of the
    /// pin's functions.
    pub state: String,
    /// The state exactly as the page prints it (`1`, `low`, `Any value`,
    /// `MTCK`): a word of the quote's passages.
    #[serde(default)]
    pub printed: String,
    pub quote: Passages,
    pub page: u32,
}

/// The words that state a row: one or more passages, each exactly as its
/// page prints it (a table's heading and its row are two). Given as one
/// text, it is one passage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(transparent)]
pub struct Passages(pub Vec<String>);

impl<'de> Deserialize<'de> for Passages {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: sparksmith_generator_sdk::step::serde::Deserializer<'de>,
    {
        use sparksmith_generator_sdk::step::serde::de::{self, SeqAccess, Visitor};
        // A visitor of its own, not an untagged enum: that buffers the
        // value, floats included, and a plugin may hold no floating point.
        struct OneOrMore;
        impl<'de> Visitor<'de> for OneOrMore {
            type Value = Passages;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a passage, or a list of passages")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Passages, E> {
                Ok(Passages(vec![text.to_string()]))
            }
            fn visit_string<E: de::Error>(self, text: String) -> Result<Passages, E> {
                Ok(Passages(vec![text]))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Passages, A::Error> {
                let mut list = Vec::new();
                while let Some(passage) = seq.next_element::<String>()? {
                    list.push(passage);
                }
                Ok(Passages(list))
            }
        }
        deserializer.deserialize_any(OneOrMore)
    }
}

impl Passages {
    /// The passages with words, trimmed.
    fn each(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|p| p.trim()).filter(|p| !p.is_empty())
    }

    pub fn is_empty(&self) -> bool {
        self.each().next().is_none()
    }

    /// The passages as one text for a person, set apart by " … ".
    pub fn text(&self) -> String {
        self.each().collect::<Vec<_>>().join(" \u{2026} ")
    }

    /// Whether every passage is printed on `page`, as a passage of its own.
    pub fn printed_on(&self, page: &str) -> bool {
        !self.is_empty() && self.each().all(|passage| written(page, passage))
    }
}

impl core::fmt::Display for Passages {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.text())
    }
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

impl Work {
    /// A new chunk: none of the last one's rows, held, sent back or given
    /// up, and no attempts counted.
    fn clear_rows(&mut self) {
        self.header_named.clear();
        self.rows.clear();
        self.ignored.clear();
    }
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
    /// The modes in hand are held: their rules are made.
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
    /// Over the chunks so far: the pin states held, and the chunks left
    /// open, with the last one's why.
    #[serde(default)]
    pub read: u32,
    #[serde(default)]
    pub open: u32,
    #[serde(default)]
    pub why: String,
    /// The modes in hand (their ids) whose quote does not name the pin,
    /// though their page does (a table row under a column that names
    /// it): written, but left for the person to confirm.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_named: Vec<String>,
    /// The chunk's rows as judged so far, one at a time: kept, sent back
    /// or given up ([`crate::rows`]).
    #[serde(default, skip_serializing_if = "crate::rows::Judged::is_empty")]
    pub rows: crate::rows::Judged<Mode>,
    /// The word to the model about rows it gave outside the chunk, which
    /// are dropped ([`crate::rows::ignored`]); empty when none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ignored: String,
}

/// The pins are written and their defaults decided: on to the modes, or
/// past them with why when the pins were not applied.
pub fn start(state: &mut State) -> Vec<Request> {
    let work = &mut state.devices;
    work.attempt = 1;
    work.note.clear();
    work.from = 1;
    work.clear_rows();
    work.per = crate::pins::CHUNK;
    work.next_per = work.per;
    work.read = 0;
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
        _ => return None,
    })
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
    // Rows already held or given up are not read again; each other row is
    // judged on its own once its pages are in hand (`dev-cite`).
    let known = state.devices.rows.settled(Mode::id);
    let (from, to) = span(state);
    // A row of a pin outside the chunk is another chunk's: dropped, with
    // one word to the model, never judged, sent back or counted.
    let (modes, outside): (Vec<Mode>, Vec<Mode>) = read
        .modes
        .into_iter()
        .filter(|mode| !known.contains(&mode.id()))
        .partition(|mode| pin(state, &mode.pin).is_some());
    let names: Vec<String> = outside
        .iter()
        .map(|m| format!("{} in {}", m.pin.trim(), m.mode))
        .collect();
    state.devices.ignored = crate::rows::ignored(from, to, &names).unwrap_or_default();
    let read = Read { modes };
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
    if read.modes.is_empty() && state.devices.rows.is_empty() {
        // These rows take no mode: on to the next.
        state.devices.modes.clear();
        return advance(state);
    }
    state.devices.modes = read.modes;
    crate::ask(state, "dev-cite", Phase::Devices)
}

/// The rows just read, each judged on its own against `pages`
/// ([`crate::rows`]): those that hold are kept; those that do not go back
/// to the model with why, each with attempts of its own, until they are
/// spent and it is left open. A row sent back that the answer leaves out
/// has had an attempt too (its id, pin and mode, stays whatever is
/// corrected). Once none is sent back, the rows kept go on.
fn judged(state: &mut State, pages: &BTreeMap<u32, String>) -> Vec<Request> {
    let rows = core::mem::take(&mut state.devices.modes);
    let mut ledger = core::mem::take(&mut state.devices.rows);
    let limit = state.devices.attempts;
    ledger.judge(
        rows.clone(),
        Mode::id,
        limit,
        crate::rows::LeftOut::Counted,
        |mode, earlier| row_why(state, mode, earlier, pages),
    );
    // Held only by its page naming the pin: written, for the person.
    let by_page: Vec<String> = rows
        .iter()
        .filter(|mode| ledger.kept.contains(mode) && by_page(state, mode, pages))
        .map(Mode::id)
        .collect();
    state.devices.header_named.extend(by_page);
    if let Some(note) = ledger.note() {
        state.devices.rows = ledger;
        state.devices.note = crate::pins::cut(
            format!("{} {note}", state.devices.ignored)
                .trim()
                .to_string(),
        );
        return crate::ask(state, "dev-read", Phase::Devices);
    }
    // None sent back: the rows kept are the chunk's; those given up are
    // left open, each with why.
    let (kept, dropped) = ledger.done();
    state.devices.modes = kept;
    state.devices.note.clear();
    let mut requests = Vec::new();
    if !dropped.is_empty() {
        let open: Vec<Decision> = dropped
            .iter()
            .flat_map(|(mode, why)| decisions_of(state, core::slice::from_ref(mode), false, why))
            .collect();
        requests.extend(crate::pins::records(open));
        let work = &mut state.devices;
        work.open = work.open.saturating_add(1);
        work.why = crate::pins::cut(
            dropped
                .iter()
                .map(|(_, why)| why.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if state.devices.modes.is_empty() {
        requests.extend(advance(state));
    } else {
        requests.extend(settled(state));
    }
    requests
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
        work.clear_rows();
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
    work.held = false;
    work.clear_rows();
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
    let (read, open) = (work.read, work.open);
    let why = crate::pins::cut(work.why.clone());
    if open == 0 {
        handed_on(
            state,
            Vec::new(),
            crate::STATUS_DONE,
            &format!("{read} pin state(s) read."),
        )
    } else {
        handed_on(
            state,
            Vec::new(),
            crate::STATUS_OPEN,
            &format!("{read} pin state(s) read; not written: {why}"),
        )
    }
}

/// What is wrong with the rows' shape, in words for the model; None when
/// nothing (each row's [`shape_why`], numbered).
#[cfg(test)]
fn shape(modes: &[Mode]) -> Option<String> {
    modes.iter().enumerate().find_map(|(at, mode)| {
        let earlier: Vec<&Mode> = modes[..at].iter().collect();
        shape_why(mode, &earlier).map(|why| format!("Row {}: {why}", at + 1))
    })
}

/// What is wrong with one row's shape (given `earlier`, the rows before it
/// and those already held), in words for the model; None when nothing.
fn shape_why(mode: &Mode, earlier: &[&Mode]) -> Option<String> {
    if !KINDS.contains(&mode.kind.as_str()) {
        return Some(format!(
            "\"{}\" is not a kind; give {}.",
            mode.kind,
            KINDS.join(" or ")
        ));
    }
    if [&mode.mode, &mode.pin, &mode.state, &mode.printed]
        .iter()
        .any(|text| text.trim().is_empty())
        || mode.quote.is_empty()
        || mode.page == 0
    {
        return Some(
            "give the mode, the pin, its state, the state as printed, and the words and page that state it.".into(),
        );
    }
    if let Some(bad) = [&mode.pin, &mode.state]
        .into_iter()
        .find(|name| !crate::rules::plain(name))
    {
        return Some(format!(
            "\"{bad}\" is not a name as the datasheet prints it."
        ));
    }
    // A strapping state is typed: the level, or none; never the printed
    // words, which go in `printed`.
    if mode.kind == STRAPPING && !LEVELS.contains(&mode.state.trim()) {
        return Some(format!(
            "{} in {}: a strapping state is {}, not \"{}\"; give the printed words in printed.",
            mode.pin.trim(),
            mode.mode,
            LEVELS.join(", "),
            mode.state.trim()
        ));
    }
    if earlier.iter().any(|m| m.id() == mode.id()) {
        return Some(format!(
            "{} in {} is given twice. Give each pin once per mode.",
            mode.pin, mode.mode
        ));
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

/// Whether `mode` holds only by its page naming the pin (the quote, a
/// table's row, does not): written, but left for the person.
fn by_page(state: &State, mode: &Mode, pages: &BTreeMap<u32, String>) -> bool {
    crate::devmodes::pin(state, mode.pin.trim()).is_some_and(|held| {
        !named_in(&mode.quote.text(), held)
            && pages
                .get(&mode.page)
                .is_some_and(|page| named_in(page, held))
    })
}

/// Why one row does not hold, in words for the model; None when it holds.
/// Its shape (given `earlier`: the rows before it and those already held),
/// its pin among the chunk's, its passages printed on its page, naming the
/// pin and stating its state. Each row is judged on its own: one that does
/// not hold never takes its neighbours with it.
fn row_why(
    state: &State,
    mode: &Mode,
    earlier: &[&Mode],
    pages: &BTreeMap<u32, String>,
) -> Option<String> {
    let pin = mode.pin.trim();
    let row = format!("{pin} in {}", mode.mode);
    if let Some(why) = shape_why(mode, earlier) {
        return Some(format!("{row}: {why}"));
    }
    let Some(held) = crate::devmodes::pin(state, pin) else {
        let (from, to) = span(state);
        return Some(format!(
            "{row}: give only the pins in rows {from} to {to} of the pin table, named as it names them; {pin} is not one of them."
        ));
    };
    let Some(page) = pages.get(&mode.page) else {
        return Some(format!(
            "{row}: page {} was not read; give one of pages {}.",
            mode.page,
            page_list(state)
        ));
    };
    if !mode.quote.printed_on(page) {
        return Some(format!(
            "{row}: the quote is not printed on page {} as given. Give the quote as a list of passages, each exactly as the page prints it, never joined with marks of your own.",
            mode.page
        ));
    }
    if !crate::modes::stated(&mode.quote.text(), &mode.printed) {
        return Some(format!(
            "{row}: the quote does not give the state as printed, {}, as a word of its own.",
            mode.printed.trim()
        ));
    }
    // The pin may be named by its name or by any of its functions (IO36
    // as GPIO36, IO54 as MTDO), in the quote or, for a table row under a
    // column that names it, on its page.
    if !named_in(&mode.quote.text(), held) && !named_in(page, held) {
        return Some(format!(
            "{row}: neither the quote nor page {} names {pin} or one of its functions ({}).",
            mode.page,
            held.functions.join(", ")
        ));
    }
    if !crate::modes::stated(page, &mode.mode) {
        return Some(format!(
            "{row}: the mode {} is not printed on page {}.",
            mode.mode, mode.page
        ));
    }
    if mode.kind == DEBUG && !held.functions.iter().any(|l| l == mode.state.trim()) {
        return Some(format!(
            "{row}: {} is not one of its functions ({}); a debug row names the function the pin carries.",
            mode.state,
            held.functions.join(", ")
        ));
    }
    None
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
            judged(state, &pages)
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

/// Nothing is written: the modes stay open with why.
fn give_up(state: &mut State, why: &str) -> Vec<Request> {
    state.devices.note = crate::pins::cut(why.to_string());
    unsettled(state)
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
    decisions_of(state, &state.devices.modes, held, note)
}

/// [`decisions`] for `modes`.
fn decisions_of(state: &State, modes: &[Mode], held: bool, note: &str) -> Vec<Decision> {
    modes
        .iter()
        .map(|mode| {
            let why = match mode.state.trim() {
                DONT_CARE => format!(
                    "Page {} states it: {} ({} as printed: the mode does not read the pin; no rule).",
                    mode.page, mode.quote, mode.printed.trim()
                ),
                _ => format!(
                    "Page {} states it: {} ({} as printed).",
                    mode.page, mode.quote, mode.printed.trim()
                ),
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
                    quote: crate::pins::cut(mode.quote.text()),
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
            printed: state.into(),
            quote: Passages(vec![format!("{pin} {state} Download Boot")]),
            page: 3,
        }
    }

    #[test]
    fn a_strapping_state_is_typed_a_level_or_none_never_the_printed_words() {
        for level in LEVELS {
            assert_eq!(shape(&[mode("strapping", "IO60", level)]), None, "{level}");
        }
        // As printed in Table 4-3 (1, 0, Any value): refused, naming the
        // typed states; the printed words belong in printed.
        for printed in ["1", "0", "Any value"] {
            assert!(
                shape(&[mode("strapping", "IO60", printed)])
                    .is_some_and(|w| w.contains("a strapping state is high, low, dont-care")),
                "{printed}"
            );
        }
        // A debug state is a function name, not a level.
        assert_eq!(shape(&[mode("debug", "IO54", "MTDO")]), None);
        let mut unprinted = mode("strapping", "IO60", "high");
        unprinted.printed.clear();
        assert!(shape(&[unprinted]).is_some_and(|w| w.contains("the state as printed")));
    }

    #[test]
    fn a_quote_is_one_passage_or_a_list_each_printed_on_its_page() {
        let one: Mode = codec::read(
            br#"{"kind":"debug","mode":"JTAG","page":4,"pin":"IO0","quote":"IO0 CARRIES TCK","state":"TCK"}"#,
            4096,
        )
        .unwrap_or_default();
        assert_eq!(one.quote, Passages(vec!["IO0 CARRIES TCK".into()]));
        let two: Mode = codec::read(
            br#"{"kind":"debug","mode":"JTAG","page":4,"pin":"IO0","quote":["JTAG DEBUG","IO0 CARRIES TCK"],"state":"TCK"}"#,
            4096,
        )
        .unwrap_or_default();
        assert_eq!(two.quote.text(), "JTAG DEBUG \u{2026} IO0 CARRIES TCK");
        let page = "JTAG DEBUG MODE. IN IT IO0 CARRIES TCK.";
        assert!(two.quote.printed_on(page));
        // Joined with a mark of the model's own: not printed as given.
        let joined = Passages(vec!["JTAG DEBUG | IO0 CARRIES TCK".into()]);
        assert!(!joined.printed_on(page));
        assert!(!Passages(vec![" ".into()]).printed_on(page));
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
