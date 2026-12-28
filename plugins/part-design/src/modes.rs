//! Step 2 of the flow, the pin modes (`docs/design/decision-engine.md`
//! Â§7.1): which function each pin takes when nothing is selected, its
//! default. It runs after the pins are applied to the made part's draft
//! ([`crate::next`]); with pins that were not applied it is not reached,
//! and says so.
//!
//! The model reads off the pin table what the table prints for each pin's
//! default or reset state (`printed`) and the function those words name.
//! Every value is then held, before anything is written:
//!
//! - the printed words are on the pin table's page, as whole words;
//! - words the bundle's reset map knows (`data/maps/reset-states.json`)
//!   describe a state, never a function: the pin has no default, by that
//!   rule, whatever the model named. A phrase the map does not know leaves
//!   the pin to the model; nothing is guessed from a near match;
//! - the engine sets each default by its label (`assist.pinout_edit`'s
//!   `defaults`) and refuses a pin that is not there or a default that is
//!   not one of that pin's functions;
//! - the preview of the document with the defaults finds no conflict
//!   between them and no rule they break.
//!
//! A refusal goes back to the model in the checker's words while the
//! policy allows. Then no default is written; where the policy says `ask`,
//! the person chooses each pin's default among its functions, beside the
//! page (`data/items/defaults.json`), and their choices go through the same
//! engine checks. What stays unwritten stays open, with why, for the
//! review to list.
use crate::{Phase, Request, Stage, State, ask, decision, json, verified};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Answer, Candidate, Confidence, Evidence, Source, Status, Usage, limits,
};

/// The decision kind of one pin's default, as the manifest declares it.
pub const KIND_DEFAULT: &str = "pin.default";
/// The bundle's phrases for a state at reset that is no function.
pub const RESET_MAP: &str = "data/maps/reset-states.json";
/// The prompt and schema of the model's reading.
pub const PROMPT: &str = "pin-defaults";
/// The layout of the item that asks the person for the defaults left open
/// (`data/items/defaults.json`).
pub const LAYOUT: &str = "defaults";
/// The item's answering part, once per pin (`default/0`, `default/1`, â¦).
const CHOICE: &str = "default";
/// The option for no default: a state at reset.
const NO_DEFAULT: &str = "";
/// The preview's findings that mean the defaults do not hold together:
/// two defaults on one single-signal role, a default that is not the
/// pin's, a rule the defaults break, a combination the part forbids.
pub const BROKEN: [&str; 4] = [
    "function.default_conflict",
    "function.design_default",
    "rule.default_conflict",
    "function.combination",
];

/// The step's own state ([`State::modes`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Work {
    /// How often the model is asked (the policy's `attempts`), and the
    /// attempts made.
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub attempt: u32,
    /// The reset map's phrases, once read.
    #[serde(default)]
    pub reset: Vec<String>,
    /// The pins of the chunk of pin-table rows in hand, as the working
    /// pinout gives them (`assist.pinout_rows`): what a default is chosen
    /// among.
    #[serde(default)]
    pub pins: Vec<crate::pins::Pin>,
    /// The chunk in hand (its first row and how many it spans) and how
    /// many rows the next may span, measured on this one.
    #[serde(default)]
    pub from: u32,
    #[serde(default)]
    pub per: u32,
    #[serde(default)]
    pub next_per: u32,
    /// Over the chunks so far: defaults set, pins with none (a state at
    /// reset), pins the person left, and chunks not written with the last
    /// one's why.
    #[serde(default)]
    pub set: u32,
    #[serde(default)]
    pub none: u32,
    #[serde(default)]
    pub left_n: u32,
    #[serde(default)]
    pub open_n: u32,
    #[serde(default)]
    pub why: String,
    /// The defaults in hand: as the model read them (judged once the page
    /// is read), then as judged.
    #[serde(default)]
    pub rows: Vec<Stated>,
    /// The rows whose default this step changed in the working document,
    /// so a refused answer is taken back before the next.
    #[serde(default)]
    pub written: Vec<String>,
    /// Why the last answer was refused, for the next request.
    #[serde(default)]
    pub note: String,
    /// The policy sends what stays open to the person (`unverified` is
    /// `ask` and `person` is a method), and whether they were asked.
    #[serde(default)]
    pub ask: bool,
    #[serde(default)]
    pub asked: bool,
    /// The rows in hand are the person's choices: a refusal of them is
    /// not the model's to answer.
    #[serde(default)]
    pub by_person: bool,
    /// Rows the person left without a choice: open at the end.
    #[serde(default)]
    pub left: Vec<Stated>,
    /// The rows the defaults item shows, as read.
    #[serde(default)]
    pub shown: Vec<Stated>,
    /// The item's id while it is open, else 0.
    #[serde(default)]
    pub item: u32,
    /// The person's choices so far, by the item's part (`default/0`).
    #[serde(default)]
    pub choices: BTreeMap<String, String>,
    /// The engine's words on the person's last choices, shown beside them.
    #[serde(default)]
    pub refused: String,
    /// Who answered the modes item (`"person"` or `"agent"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,
}

/// One pin's default as read and judged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Stated {
    pub number: String,
    /// What the table prints for the pin's default or reset state.
    pub printed: String,
    /// The function label, empty for none.
    pub default: String,
    /// The method: `rule:reset-state-map`, `rule:printed-label`, `model`
    /// or `person`.
    pub by: String,
    /// For the person's choice, what was read before it (`none` for no
    /// default): the correction shows as a changed value.
    #[serde(default)]
    pub read: String,
    /// The page of the pin table that prints `printed` (the table may run
    /// over several); 0 when not found, cited as the table's first page.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub page: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One pin as the model reads it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Read {
    number: String,
    #[serde(default)]
    printed: String,
    #[serde(default)]
    default: String,
}

#[derive(Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Answered {
    #[serde(default)]
    defaults: Vec<Read>,
}

/// The pins are done: on to their defaults, or past them with why when
/// the pins were not applied (the step is not reached; nothing failed).
pub fn start(state: &mut State) -> Vec<Request> {
    if state.pins != "applied" {
        let why = if state.pins == "read" {
            "the pins are read but not applied to the made part's draft"
        } else {
            "the pins were not read"
        };
        let mut requests = vec![Request::Record {
            decisions: vec![not_reached(state, why)],
        }];
        say(
            state,
            crate::STATUS_NOT_REACHED,
            &format!("Not reached: {why}."),
        );
        requests.extend(crate::next(state, Some(Stage::Modes)));
        return requests;
    }
    let work = &mut state.modes;
    work.from = 1;
    work.per = crate::pins::CHUNK;
    work.next_per = work.per;
    work.set = 0;
    work.none = 0;
    work.left_n = 0;
    work.open_n = 0;
    work.why.clear();
    ask(state, "mode-map", Phase::Modes)
}

/// The rows of the chunk in hand, 1-based and inclusive.
fn span(state: &State) -> (u32, u32) {
    crate::pins::span_of(state.modes.from, state.modes.per, state.terminals)
}

/// `pin/defaults`, open and unanswered: the step was not reached.
fn not_reached(state: &State, why: &str) -> crate::Decision {
    crate::Decision {
        id: "pin/defaults".into(),
        kind: KIND_DEFAULT.into(),
        question: crate::pins::cut(format!(
            "Which function does each pin of {} take by default? Not reached: {why}.",
            state.part
        )),
        candidates: Vec::new(),
        answer: None,
        status: Status::Open,
    }
}

/// Report the defaults stage's outcome (the result's `stages`).
fn say(state: &mut State, status: &str, reason: &str) {
    crate::report(state, Stage::Modes.name(), status, reason);
}

/// The request for `what`, a `mode-*` step.
pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let call = |entry: &str, params: String, want: &[&str]| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    Some(match what {
        "mode-map" => Request::Data {
            id,
            file: RESET_MAP.into(),
            want: vec!["/reset".into()],
        },
        "mode-pins" => {
            let (from, to) = span(state);
            crate::pins::rows_call(state, id, from, to)
        }
        "mode-page" => Request::Data {
            id,
            file: state.pin_text.clone(),
            want: vec!["/text".into()],
        },
        "mode-read" => Request::Model {
            id,
            prompt: PROMPT.into(),
            values: crate::text_map(&[
                ("attempt", state.modes.attempt.to_string()),
                ("note", state.modes.note.clone()),
                ("package", state.code.clone()),
                ("part", state.part.clone()),
                ("terminals", state.terminals.to_string()),
                ("from", span(state).0.to_string()),
                ("to", span(state).1.to_string()),
            ]),
            context: vec![state.pin_text.clone()],
            schema: PROMPT.into(),
            tools: Vec::new(),
            samples: 1,
        },
        "mode-edit" | "mode-clear" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Patch<'a> {
                row: String,
                #[serde(skip_serializing_if = "Option::is_none")]
                default: Option<&'a str>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Doc<'a> {
                handle: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Pins<'a> {
                defaults: Vec<Patch<'a>>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Edit<'a> {
                doc: Doc<'a>,
                pins: Pins<'a>,
            }
            // Clear what an earlier answer wrote, then (for an edit) set
            // this answer's defaults: a pin with none is cleared too.
            let mut defaults: Vec<Patch<'_>> = state
                .modes
                .written
                .iter()
                .filter(|row| {
                    what == "mode-clear"
                        || !state
                            .modes
                            .rows
                            .iter()
                            .any(|s| crate::pins::row_key(&s.number) == **row)
                })
                .map(|row| Patch {
                    row: row.clone(),
                    default: None,
                })
                .collect();
            if what == "mode-edit" {
                defaults.extend(state.modes.rows.iter().map(|s| Patch {
                    row: crate::pins::row_key(&s.number),
                    default: (!s.default.is_empty()).then_some(s.default.as_str()),
                }));
            }
            call(
                "assist.pinout_edit",
                json(&Edit {
                    doc: Doc {
                        handle: &state.pin_doc,
                    },
                    pins: Pins { defaults },
                }),
                &["/handle"],
            )
        }
        "mode-ask" => item(state, id),
        "mode-preview" => {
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
        "mode-apply" => {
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

/// A call or a data read answered: `view` is its reply as the `want`
/// paths select it, `refusal` the host's or engine's words when refused.
pub fn replied(state: &mut State, what: &str, view: &str, refusal: Option<String>) -> Vec<Request> {
    match (what, refusal) {
        ("mode-map", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Map {
                #[serde(rename = "/reset", default)]
                reset: Vec<String>,
            }
            let map: Map = match refusal {
                None => decode!(state, view, "the engine's reply"),
                Some(_) => Map::default(),
            };
            state.modes.reset = map.reset;
            ask(state, "mode-pins", Phase::Modes)
        }
        ("mode-pins", None) => {
            let pins = match crate::pins::rows_read(view) {
                Ok(pins) => pins,
                Err(why) => return crate::unreadable(state, why),
            };
            if let Some(per) = crate::pins::pins_fit(&pins) {
                // More than the state keeps at once: fewer rows a chunk.
                state.modes.per = per;
                state.modes.next_per = per;
                return ask(state, "mode-pins", Phase::Modes);
            }
            state.modes.pins = pins;
            ask(state, "mode-read", Phase::Modes)
        }
        ("mode-pins", Some(why)) => give_up(state, &format!("the pins could not be read: {why}")),
        ("mode-page", refusal) => {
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
            judged(state, &page.text)
        }
        ("mode-edit", Some(why)) if state.modes.by_person => again(state, why),
        ("mode-edit", Some(why)) => again(
            state,
            format!(
                "The engine refused the defaults: {why}. Name for each pin one of the functions you gave it."
            ),
        ),
        ("mode-edit", None) => {
            state.modes.written = state
                .modes
                .rows
                .iter()
                .map(|s| crate::pins::row_key(&s.number))
                .collect();
            ask(state, "mode-preview", Phase::Modes)
        }
        ("mode-preview", Some(why)) => give_up(state, &format!("the preview was refused: {why}")),
        ("mode-preview", None) => {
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
                .filter(|f| BROKEN.contains(&f.code.as_str()))
                .map(|f| f.message)
                .collect();
            if broken.is_empty() {
                ask(state, "mode-apply", Phase::Modes)
            } else if state.modes.by_person {
                again(
                    state,
                    format!(
                        "With these defaults the part breaks its own rules: {}",
                        broken.join(" ")
                    ),
                )
            } else {
                again(
                    state,
                    format!(
                        "With these defaults the part breaks its own rules: {} Give the defaults exactly as the table prints them.",
                        broken.join(" ")
                    ),
                )
            }
        }
        ("mode-apply", Some(why)) => give_up(state, &format!("the import was refused: {why}")),
        ("mode-apply", None) => settled(state),
        ("mode-clear", _) => {
            state.modes.written.clear();
            unsettled(state)
        }
        _ => Vec::new(),
    }
}

/// The model's reading of the chunk in hand answered: held to the page
/// once its text is read.
pub fn modeled(
    state: &mut State,
    answers: &[String],
    handles: &[String],
    said: String,
    limit: usize,
) -> Vec<Request> {
    let text = answers.first().filter(|text| !text.is_empty());
    if text.is_none() && !handles.is_empty() {
        // Larger than an answer the run can read: the chunk is halved.
        return too_large(state, "is larger than an answer the run can read");
    }
    let Some(answer) = text.and_then(|text| codec::read::<Answered>(text.as_bytes(), limit).ok())
    else {
        return again(state, said);
    };
    let (from, to) = span(state);
    let rows = usize::try_from(to.saturating_sub(from) + 1).unwrap_or(1);
    let held = json(&answer.defaults).len();
    if held > crate::rules::HELD_BYTES {
        return too_large(state, "holds more than the run can keep at once");
    }
    state.modes.next_per = crate::pins::fit(
        rows,
        &[
            (text.map_or(0, String::len), limits::EVENT_BYTES),
            (held, crate::rules::HELD_BYTES),
            (json(&state.modes.pins).len(), crate::pins::PINS_BYTES),
        ],
    );
    // As read; judged against the page once its text is read.
    state.modes.rows = answer
        .defaults
        .into_iter()
        .map(|read| Stated {
            number: read.number,
            printed: read.printed,
            default: read.default,
            by: String::new(),
            read: String::new(),
            page: 0,
        })
        .collect();
    ask(state, "mode-page", Phase::Modes)
}

/// The chunk's reading held to the pin table's page and to the chunk's
/// pins: refused back to the model, or written. Pre-tokenizes each pin-table
/// page ONCE per step so large 32-row chunks over 13+ page MCU tables stay well
/// inside the WASM work limit.
fn judged(state: &mut State, page: &str) -> Vec<Request> {
    let pages = crate::rules::sections(page);
    let mut page_index = PageWordsIndex::from_sections(&pages, page);
    let reset_words: Vec<Vec<String>> = state.modes.reset.iter().map(|p| words(p)).collect();
    // A pin outside the chunk is another chunk's: dropped, with one word
    // to the model should it be asked again, never a refusal of the rest.
    let (from, to) = span(state);
    let (inside, outside): (Vec<Stated>, Vec<Stated>) = core::mem::take(&mut state.modes.rows)
        .into_iter()
        .partition(|s| {
            let row = crate::pins::row_key(s.number.trim());
            state.modes.pins.iter().any(|p| p.row == row)
        });
    state.modes.rows = inside;
    let names: Vec<String> = outside
        .iter()
        .map(|s| format!("pin {}", s.number.trim()))
        .collect();
    let ignored = crate::rows::ignored(from, to, &names);
    let read: Vec<Read> = state
        .modes
        .rows
        .iter()
        .map(|s| Read {
            number: s.number.clone(),
            printed: s.printed.clone(),
            default: s.default.clone(),
        })
        .collect();
    match judge_indexed(
        &mut page_index,
        &reset_words,
        &state.pages.pin_pages_words(),
        &read,
    ) {
        Err(why) => {
            for row in &mut state.modes.rows {
                row.page = page_index.find_page_for_phrase(&row.printed);
            }
            match ignored {
                Some(ignored) => again(state, format!("{ignored} {why}")),
                None => again(state, why),
            }
        }
        Ok(rows) if rows.is_empty() => {
            // These rows state no default: nothing to write.
            state.modes.rows.clear();
            advance(state)
        }
        Ok(rows) => {
            let unnamed: Vec<String> = rows
                .iter()
                .filter(|r| r.by == "model" && r.default.is_empty())
                .map(|r| format!("pin {} (the table prints {})", r.number, r.printed))
                .collect();
            state.modes.rows = rows;
            if unnamed.is_empty() {
                return ask(state, "mode-edit", Phase::Modes);
            }
            // A "no default" for words that name no known state at reset:
            // the person confirms it, with "None: a state at reset" among
            // the pin's functions. The model is not asked again.
            give_up(
                state,
                &format!(
                    "The model reads no default for {}, words that name no state at reset it knows.",
                    unnamed.join(", ")
                ),
            )
        }
    }
}

/// The chunk in hand is too large for the wire (`what`): asked again over
/// half its rows. A single row that does not fit is left unwritten.
fn too_large(state: &mut State, what: &str) -> Vec<Request> {
    let (from, to) = span(state);
    let rows = to.saturating_sub(from) + 1;
    if rows > 1 {
        let work = &mut state.modes;
        work.per = (rows / 2).max(1);
        work.next_per = work.per;
        work.attempt = 1;
        work.note.clear();
        return ask(state, "mode-pins", Phase::Modes);
    }
    let why = format!("the defaults of row {from} alone {what}.");
    state.modes.rows.clear();
    give_up(state, &why)
}

/// On from the chunk in hand: the next chunk's rows, or the stage's end.
fn advance(state: &mut State) -> Vec<Request> {
    let (_, to) = span(state);
    let work = &mut state.modes;
    work.rows.clear();
    work.written.clear();
    work.left.clear();
    work.shown.clear();
    work.choices.clear();
    work.refused.clear();
    work.by_person = false;
    work.asked = false;
    work.attempt = 1;
    work.note.clear();
    if to < state.terminals {
        work.from = to + 1;
        work.per = work.next_per.max(1);
        return ask(state, "mode-pins", Phase::Modes);
    }
    work.pins.clear();
    let (set, none, left, open) = (work.set, work.none, work.left_n, work.open_n);
    let why = crate::pins::cut(work.why.clone());
    if set + none + left + open == 0 {
        // The table states no default: nothing to write, which is the
        // model's word for it and no more.
        let decision = decision(
            "pin/defaults",
            KIND_DEFAULT,
            question(state),
            Answer {
                value: "none stated".into(),
                by: "model".into(),
                why: crate::pins::cut(format!(
                    "{} no default or reset state for any pin.",
                    state.pages.pin_pages_state()
                )),
                verified: Vec::new(),
                confidence: Confidence::Low,
                usage: Usage::default(),
                revision: 0,
            },
            Status::Unverified,
        );
        let mut requests = vec![Request::Record {
            decisions: vec![decision],
        }];
        say(
            state,
            crate::STATUS_DONE,
            "The pin table states no default for any pin.",
        );
        requests.extend(crate::next(state, Some(Stage::Modes)));
        return requests;
    }
    let (status, sentence) = if set + none == 0 {
        (crate::STATUS_OPEN, format!("Not written: {why}"))
    } else if open > 0 {
        (
            crate::STATUS_OPEN,
            format!("{set} set; {none} with none, a state at reset; not written: {why}"),
        )
    } else if left > 0 {
        (
            crate::STATUS_OPEN,
            format!(
                "{set} set; {none} with none, a state at reset; {left} left open by {}.",
                crate::actor_phrase(&state.modes.actor)
            ),
        )
    } else {
        (
            crate::STATUS_DONE,
            format!("{set} set; {none} with none, a state at reset."),
        )
    };
    say(state, status, &sentence);
    crate::next(state, Some(Stage::Modes))
}

/// The rules over the model's rows: each printed state on the page as
/// whole words; a reset phrase is no default, by the map; a pin named
/// twice, or a function given for words that name none, is refused.
#[cfg(test)]
fn judge(
    page: &str,
    reset: &[String],
    pin_pages: &str,
    read: &[Read],
) -> Result<Vec<Stated>, String> {
    let pages = crate::rules::sections(page);
    let mut index = PageWordsIndex::from_sections(&pages, page);
    let reset_words: Vec<Vec<String>> = reset.iter().map(|p| words(p)).collect();
    judge_indexed(&mut index, &reset_words, pin_pages, read)
}

fn judge_indexed(
    index: &mut PageWordsIndex<'_>,
    reset_words: &[Vec<String>],
    pin_pages: &str,
    read: &[Read],
) -> Result<Vec<Stated>, String> {
    let mut rows: Vec<Stated> = Vec::new();
    let mut missing = Vec::new();
    for row in read {
        let number = row.number.trim();
        let printed = row.printed.trim();
        if rows.iter().any(|r| r.number == number) {
            return Err(format!("Pin {number} is given twice. Give each pin once."));
        }
        let printed_words = words(printed);
        let found_page = if printed.is_empty() || printed_words.is_empty() {
            None
        } else {
            index.find_words(&printed_words)
        };
        let Some(page_num) = found_page else {
            missing.push(format!("pin {number}'s {printed}"));
            continue;
        };
        let default = row.default.trim();
        let (default, by) = if reset_words
            .iter()
            .any(|phrase| !phrase.is_empty() && phrase.as_slice() == printed_words.as_slice())
        {
            // A state at reset: the pin has no default, whatever was named.
            (String::new(), "rule:reset-state-map")
        } else if default.is_empty() {
            // No default, as the model reads it: a typed answer like any
            // other, never pressed into a function. The words are no state
            // the reset map knows, so it is the person's to confirm
            // ([`judged`]).
            (String::new(), "model")
        } else if words(default) == printed_words {
            (default.to_string(), "rule:printed-label")
        } else {
            (default.to_string(), "model")
        };
        rows.push(Stated {
            number: number.to_string(),
            printed: printed.to_string(),
            default,
            by: by.to_string(),
            read: String::new(),
            page: page_num,
        });
    }
    if missing.is_empty() {
        Ok(rows)
    } else {
        Err(format!(
            "Not printed on {} as given: {}. Give the default or reset state exactly as the pin table prints it.",
            pin_pages,
            missing.join(", ")
        ))
    }
}

/// Whether `c` is a CJK ideograph or East Asian syllabary character that can
/// appear directly adjacent to ASCII signal names without intervening spaces
/// (e.g. `1、VDD供电3.3～5.5VDC` or `3、NC空脚`).
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
    )
}

/// Whether `c` separates words in table cells or CJK/fullwidth text.
pub(crate) fn is_word_separator(c: char) -> bool {
    c.is_whitespace()
        || c == '/'
        || matches!(
            c as u32,
            0x3000..=0x303F // CJK Symbols and Punctuation (、 。 「 」 【 】 etc.)
                | 0xFF01..=0xFF0F // Fullwidth punctuation (! .. /)
                | 0xFF1A..=0xFF20 // Fullwidth punctuation (: .. @)
                | 0xFF3B..=0xFF40 // Fullwidth brackets
                | 0xFF5B..=0xFF65 // Fullwidth braces, ～, halfwidth ideographic punct
        )
}

/// Whether `c` is edge punctuation or a quotation mark (ASCII or typographic
/// Unicode quotes such as `“U”` / `‘K’` / `«U»`) that bounds a cell or quoted
/// code and should be trimmed from token ends.
pub(crate) fn is_edge_punct(c: char) -> bool {
    matches!(
        c,
        ',' | ';'
            | ':'
            | '('
            | ')'
            | '['
            | ']'
            | '.'
            | '"'
            | '\''
            | '\u{2018}' // ‘
            | '\u{2019}' // ’
            | '\u{201A}' // ‚
            | '\u{201C}' // “
            | '\u{201D}' // ”
            | '\u{201E}' // „
            | '\u{00AB}' // «
            | '\u{00BB}' // »
            | '\u{2039}' // ‹
            | '\u{203A}' // ›
            | '\u{FF02}' // ＂
            | '\u{FF07}' // ＇
    )
}

fn normalize_word_piece(piece: &str) -> String {
    let mut s = String::with_capacity(piece.len());
    for ch in piece.chars() {
        match ch {
            '\u{2212}' | '\u{2013}' => s.push('-'),
            _ => s.push(ch.to_ascii_lowercase()),
        }
    }
    s
}

/// The words of `text`, lower case: split at white space, "/", CJK/fullwidth
/// punctuation, and transitions between CJK script characters and non-CJK
/// characters (keeping ASCII-to-ASCII boundaries intact so `IN` never matches
/// `PIN` and `VIN` never matches `VIN1`), each without the punctuation or
/// ASCII/Unicode quotes that bound a table cell or quoted name. Every word
/// check of the pages reads them so ([`stated`]).
pub(crate) fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(is_word_separator) {
        if raw.is_empty() {
            continue;
        }
        let mut start = 0usize;
        let mut prev_cjk: Option<bool> = None;
        for (idx, ch) in raw.char_indices() {
            let cur_cjk = is_cjk_char(ch);
            if let Some(prev) = prev_cjk
                && prev != cur_cjk
            {
                let piece = raw[start..idx].trim_matches(is_edge_punct);
                if !piece.is_empty() {
                    out.push(normalize_word_piece(piece));
                }
                start = idx;
            }
            prev_cjk = Some(cur_cjk);
        }
        let tail = raw[start..].trim_matches(is_edge_punct);
        if !tail.is_empty() {
            out.push(normalize_word_piece(tail));
        }
    }
    out
}

/// Whether `c` is a Unicode superscript digit (`⁰`..`⁹`) used for datasheet
/// footnote markers (e.g. `VDD¹`, `RESET¹²`).
fn is_superscript_digit(c: char) -> bool {
    superscript_digit_value(c).is_some()
}

fn superscript_digit_value(c: char) -> Option<u32> {
    match c {
        '\u{2070}' => Some(0),
        '\u{00B9}' => Some(1),
        '\u{00B2}' => Some(2),
        '\u{00B3}' => Some(3),
        '\u{2074}' => Some(4),
        '\u{2075}' => Some(5),
        '\u{2076}' => Some(6),
        '\u{2077}' => Some(7),
        '\u{2078}' => Some(8),
        '\u{2079}' => Some(9),
        _ => None,
    }
}

/// Trailing datasheet footnote marker split from a pin name or function label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrailingFootnote<'a> {
    /// Identifier with only the trailing footnote marker(s) removed.
    pub clean: &'a str,
    /// Footnote number(s) removed (`1..=99`).
    pub nums: Vec<u32>,
    /// Whether any Unicode superscript digit was removed.
    pub is_superscript: bool,
}

/// Detect a literal trailing datasheet footnote marker on a submitted pin name
/// or function label without stripping ordinary trailing punctuation (`'`, `]`,
/// `.`, `+`, `-`, `#`, `}`, etc.).
///
/// Returns `Some` only when one or more trailing Unicode superscript digits
/// (`¹`..`⁹`, `⁰`) or trailing parenthesized 1..=2 digit footnote numbers
/// `(1)`..`(99)` / `(1,2)` are actually removed from the very end of `raw`.
pub(crate) fn split_trailing_footnote(raw: &str) -> Option<TrailingFootnote<'_>> {
    let mut s = raw;
    let mut nums = Vec::new();
    let mut is_superscript = false;
    loop {
        // 1. Trailing Unicode superscript digits (e.g. `VREF¹`, `VDD¹²`).
        let stripped_sup = s.trim_end_matches(is_superscript_digit);
        if stripped_sup.len() < s.len() && !stripped_sup.is_empty() {
            let sup_tail = &s[stripped_sup.len()..];
            let mut val: u32 = 0;
            let mut digits = 0usize;
            for ch in sup_tail.chars() {
                if let Some(d) = superscript_digit_value(ch) {
                    val = val.saturating_mul(10).saturating_add(d);
                    digits += 1;
                }
            }
            if (1..=2).contains(&digits) && (1..=99).contains(&val) {
                nums.push(val);
            }
            is_superscript = true;
            s = stripped_sup;
            continue;
        }
        // 1b. Trailing unambiguous footnote star/dagger symbols (leaving ASCII `*`
        // alone so active-low `CS*` and real-pin-names `NC*` are never refused).
        let stripped_sym = s.trim_end_matches(|c: char| {
            matches!(
                c,
                '\u{2217}' | '\u{204E}' | '\u{2731}' | '\u{F02A}' | '\u{2020}' | '\u{2021}'
            )
        });
        if stripped_sym.len() < s.len() && !stripped_sym.is_empty() {
            is_superscript = true;
            s = stripped_sym;
            continue;
        }
        // 2. Trailing parenthesized 1..=2 digit footnote(s), e.g. `VDD(1)`, `PC14-OSC32_IN(5)`, `VDD(1,2)`.
        if let Some(before_close) = s.strip_suffix(')')
            && let Some(open_idx) = before_close.rfind('(')
        {
            let prefix = &before_close[..open_idx];
            let inside = &before_close[open_idx + 1..];
            let mut parsed = Vec::new();
            let valid_nums = !inside.is_empty()
                && inside.split(',').all(|part| {
                    let p = part.trim();
                    if (1..=2).contains(&p.len())
                        && p.bytes().all(|b| b.is_ascii_digit())
                        && let Ok(n) = p.parse::<u32>()
                        && (1..=99).contains(&n)
                    {
                        parsed.push(n);
                        true
                    } else {
                        false
                    }
                });
            let prefix_ok = !prefix.is_empty()
                && prefix.chars().next_back().is_some_and(|c| {
                    c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '#' | ')')
                });
            if valid_nums && prefix_ok {
                nums.extend(parsed);
                s = prefix;
                continue;
            }
        }
        break;
    }
    (s.len() < raw.len() && !s.is_empty()).then_some(TrailingFootnote {
        clean: s,
        nums,
        is_superscript,
    })
}

/// Whether `c` is an overbar / macron character used by PDF text layers to
/// represent active-low bars (`\u{0304}`, `\u{0305}`, `\u{00AF}`, `\u{203E}`).
pub(crate) fn is_overbar_char(c: char) -> bool {
    matches!(c, '\u{0304}' | '\u{0305}' | '\u{00AF}' | '\u{203E}')
}

/// Strip trailing parenthesized footnote markers `(1)`..`(99)` / `(1,2)` and
/// trailing Unicode superscript digits (`¹`..`⁹`) from a printed page token
/// without loosening ASCII digit matching (`VIN1` stays `VIN1`, `VDDA` stays `VDDA`).
pub(crate) fn strip_trailing_footnote(raw: &str) -> &str {
    let mut s = raw.trim_end_matches(|c: char| is_edge_punct(c) && c != ')');
    loop {
        // 0. Trailing footnote star/dagger marks (page-side only; exact word
        //    match runs first so literal `CS*` still matches `CS*`).
        let stripped_star = s.trim_end_matches(|c: char| {
            matches!(
                c,
                '*' | '\u{2217}' | '\u{204E}' | '\u{2731}' | '\u{F02A}' | '\u{2020}' | '\u{2021}'
            )
        });
        if stripped_star.len() < s.len() && !stripped_star.is_empty() {
            s = stripped_star;
            continue;
        }
        // 1. Trailing Unicode superscript digits (e.g. `VREF¹`, `VDD¹²`).
        let stripped_sup = s.trim_end_matches(is_superscript_digit);
        if stripped_sup.len() < s.len() && !stripped_sup.is_empty() {
            s = stripped_sup;
            continue;
        }
        // 2. Trailing parenthesized 1..=2 digit footnote(s), e.g. `VDD(1)`, `PC14-OSC32_IN(5)`, `VDD(1,2)`.
        if let Some(before_close) = s.strip_suffix(')')
            && let Some(open_idx) = before_close.rfind('(')
        {
            let prefix = &before_close[..open_idx];
            let inside = &before_close[open_idx + 1..];
            let valid_nums = !inside.is_empty()
                && inside.split(',').all(|part| {
                    let p = part.trim();
                    (1..=2).contains(&p.len())
                        && p.bytes().all(|b| b.is_ascii_digit())
                        && p.parse::<u32>().is_ok_and(|n| (1..=99).contains(&n))
                });
            let prefix_ok = !prefix.is_empty()
                && prefix.chars().next_back().is_some_and(|c| {
                    c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '#' | ')')
                });
            if valid_nums && prefix_ok {
                s = prefix;
                continue;
            }
        }
        break;
    }
    s
}

/// Normalize PDF page text for footnote/overbar/wrapped-hyphen pin matching:
/// 1. Rejoin hyphen-wrapped tokens (`PC13-TAMPER-\nRTC(5)` -> `PC13-TAMPER-RTC(5)`).
/// 2. Collapse spaced macron/overline single-letter runs (`¯R¯ ¯E¯ ¯S¯ ¯E¯ ¯T¯` -> `RESET`).
/// 3. Strip standalone/combining overbar characters (`\u{0304}`, `\u{0305}`, `\u{00AF}`, `\u{203E}`).
pub(crate) fn normalize_page_for_pin_match(text: &str) -> String {
    // Pass 1: unwrap `-\n` / `-\r\n` and `_\n` / `_\r\n` between identifier
    // characters (preserving the hyphen or underscore).
    let mut unwrapped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '-' || ch == '_' {
            let mut look = chars.clone();
            let mut nl_count = 0usize;
            while let Some(&next_c) = look.peek() {
                if next_c == '\n' {
                    nl_count += 1;
                    look.next();
                } else if next_c == '\r' || (nl_count == 1 && (next_c == ' ' || next_c == '\t')) {
                    look.next();
                } else {
                    break;
                }
            }
            if nl_count == 1
                && unwrapped
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && look
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            {
                unwrapped.push(ch);
                chars = look;
                continue;
            }
        }
        unwrapped.push(ch);
    }

    // Pass 2: if page contains any overbar/macron chars, collapse runs of spaced
    // single-character overbar-marked tokens (e.g. `¯R¯  ¯E¯  ¯S¯  ¯E¯  ¯T¯` -> `RESET`)
    // and strip overbar chars from tokens.
    if !unwrapped.chars().any(is_overbar_char) {
        return unwrapped;
    }
    let mut out = String::with_capacity(unwrapped.len());
    for line in unwrapped.lines() {
        if !out.is_empty() {
            out.push('\n');
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0usize;
        let mut first = true;
        while i < tokens.len() {
            let clean_single = |tok: &str| -> Option<char> {
                if !tok.chars().any(is_overbar_char) {
                    return None;
                }
                let mut iter = tok.chars().filter(|c| !is_overbar_char(*c));
                let ch = iter.next()?;
                (iter.next().is_none()
                    && (ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/')))
                .then_some(ch)
            };
            if let Some(ch0) = clean_single(tokens[i]) {
                let mut run = String::new();
                run.push(ch0);
                let mut j = i + 1;
                while j < tokens.len() {
                    if let Some(ch_j) = clean_single(tokens[j]) {
                        run.push(ch_j);
                        j += 1;
                    } else {
                        break;
                    }
                }
                if !first {
                    out.push(' ');
                }
                first = false;
                out.push_str(&run);
                i = j;
                continue;
            }
            if !first {
                out.push(' ');
            }
            first = false;
            for c in tokens[i].chars() {
                if !is_overbar_char(c) {
                    out.push(c);
                }
            }
            i += 1;
        }
    }
    out
}

/// Tokenize page text like [`words`], additionally stripping trailing footnote
/// markers `(1)`..`(99)` and superscript digits (`¹`..`⁹`) and normalizing
/// hyphen wraps and overbar runs on the page side only.
pub(crate) fn words_footnote_stripped(text: &str) -> Vec<String> {
    let normalized = normalize_page_for_pin_match(text);
    let mut out = Vec::new();
    for raw in normalized.split(is_word_separator) {
        if raw.is_empty() {
            continue;
        }
        let mut start = 0usize;
        let mut prev_cjk: Option<bool> = None;
        for (idx, ch) in raw.char_indices() {
            let cur_cjk = is_cjk_char(ch);
            if let Some(prev) = prev_cjk
                && prev != cur_cjk
            {
                let piece = strip_trailing_footnote(&raw[start..idx]).trim_matches(is_edge_punct);
                if !piece.is_empty() {
                    out.push(normalize_word_piece(piece));
                }
                start = idx;
            }
            prev_cjk = Some(cur_cjk);
        }
        let tail = strip_trailing_footnote(&raw[start..]).trim_matches(is_edge_punct);
        if !tail.is_empty() {
            out.push(normalize_word_piece(tail));
        }
    }
    out
}

/// Pre-tokenized word cache for one page, lazily computing the footnote/overbar
/// normalized token stream at most once per page.
pub(crate) struct PageWords<'a> {
    raw: &'a str,
    exact: Vec<String>,
    stripped: Option<Vec<String>>,
}

impl<'a> PageWords<'a> {
    pub(crate) fn new(raw: &'a str) -> Self {
        Self {
            raw,
            exact: words(raw),
            stripped: None,
        }
    }

    pub(crate) fn contains_words(&mut self, phrase_words: &[String]) -> bool {
        if phrase_words.is_empty() {
            return false;
        }
        if self
            .exact
            .windows(phrase_words.len())
            .any(|w| w == phrase_words)
        {
            return true;
        }
        let stripped = self
            .stripped
            .get_or_insert_with(|| words_footnote_stripped(self.raw));
        stripped
            .windows(phrase_words.len())
            .any(|w| w == phrase_words)
    }

    pub(crate) fn contains_phrase(&mut self, phrase: &str) -> bool {
        let phrase_words = words(phrase);
        self.contains_words(&phrase_words)
    }
}

/// Pre-tokenized word index across all pin-table page sections so each page is
/// tokenized at most once per step (O(pages + rows) instead of O(pages * rows)).
pub(crate) struct PageWordsIndex<'a> {
    entries: Vec<(u32, PageWords<'a>)>,
}

impl<'a> PageWordsIndex<'a> {
    pub(crate) fn from_sections(pages: &'a BTreeMap<u32, String>, full_text: &'a str) -> Self {
        let entries = if pages.is_empty() {
            vec![(0, PageWords::new(full_text))]
        } else {
            pages
                .iter()
                .map(|(&n, text)| (n, PageWords::new(text)))
                .collect()
        };
        Self { entries }
    }

    /// Find the first page containing `phrase_words` (checking exact words across
    /// all pages first, then footnote-stripped words), returning `Some(page)`
    /// (`0` when unsectioned) or `None` if absent everywhere.
    pub(crate) fn find_words(&mut self, phrase_words: &[String]) -> Option<u32> {
        if phrase_words.is_empty() {
            return None;
        }
        for (page, pw) in &self.entries {
            if pw
                .exact
                .windows(phrase_words.len())
                .any(|w| w == phrase_words)
            {
                return Some(*page);
            }
        }
        for (page, pw) in &mut self.entries {
            if pw.contains_words(phrase_words) {
                return Some(*page);
            }
        }
        None
    }

    pub(crate) fn find_page_for_phrase(&mut self, phrase: &str) -> u32 {
        let phrase_words = words(phrase);
        self.find_words(&phrase_words).unwrap_or(0)
    }
}

/// Whether `phrase` is printed in `page` as whole words, in order.
/// Matches exact printed words first, then allows page-side trailing footnote
/// markers (`VDD(1)` -> `VDD`, `PC14-OSC32_IN(5)` -> `PC14-OSC32_IN`,
/// `VREF¹` -> `VREF`), wrapped hyphens, and spaced macron overbars without
/// loosening substring matching (`VIN` never matches `VIN1`).
pub fn stated(page: &str, phrase: &str) -> bool {
    let phrase_words = words(phrase);
    if phrase_words.is_empty() {
        return false;
    }
    let page_words = words(page);
    if page_words
        .windows(phrase_words.len())
        .any(|w| w == phrase_words.as_slice())
    {
        return true;
    }
    let stripped_page = words_footnote_stripped(page);
    stripped_page
        .windows(phrase_words.len())
        .any(|w| w == phrase_words.as_slice())
}

/// `text` with its first letter capital (`pages 14 to 15` â `Pages 14 to 15`).
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Whether two phrases are the same words, whatever the case.
#[cfg(test)]
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (words(a), words(b));
    !a.is_empty() && a == b
}

fn question(state: &State) -> String {
    crate::pins::cut(format!(
        "Which function does each pin of {} take by default?",
        state.part
    ))
}

/// The pin table's page, with what it prints for a pin.
/// The first page of `pages` that prints `printed`; 0 when none does.
#[cfg(test)]
fn printed_page(pages: &BTreeMap<u32, String>, printed: &str) -> u32 {
    let printed = printed.trim();
    if printed.is_empty() {
        return 0;
    }
    pages
        .iter()
        .find(|(_, text)| crate::written(text, printed))
        .map_or(0, |(n, _)| *n)
}

/// Where `row` is printed: its own page of the pin table; else, for a
/// table over several pages, the whole range ("pp. 14–15 pin table",
/// no one page), never a page that may not print it.
fn evidence(pages: &crate::Pages, row: Option<&Stated>) -> Evidence {
    let quote = row.map_or("", |r| r.printed.as_str());
    let found = row.map_or(0, |r| r.page);
    let (page, location) = if found != 0 {
        (found, "pin table".to_string())
    } else if pages.pin_table_last > pages.pin_table {
        (
            0,
            format!(
                "pp. {}\u{2013}{} pin table",
                pages.pin_table, pages.pin_table_last
            ),
        )
    } else {
        (pages.pin_table, "pin table".to_string())
    };
    Evidence {
        source: Source::Document,
        reference: pages.document.clone(),
        page,
        location,
        quote: quote.into(),
    }
}

/// `pin/<n>/default` for each pin, as it stands after `verified` checks.
fn decisions(state: &State, rows: &[Stated], held: bool, note: &str) -> Vec<crate::Decision> {
    rows.iter()
        .map(|row| {
            let value = if row.default.is_empty() {
                "none".to_string()
            } else {
                row.default.clone()
            };
            let why = if row.by == "person" || row.by == "agent" {
                format!(
                    "Chosen by {}; read {} ({} prints {}).",
                    crate::actor_phrase(&row.by),
                    row.read,
                    state.pages.pin_pages_words(),
                    row.printed
                )
            } else if row.default.is_empty() {
                format!(
                    "{} prints {} for it: a state at reset, no function.",
                    capital(&state.pages.pin_pages_words()),
                    row.printed
                )
            } else {
                format!(
                    "{} prints {} for it.",
                    capital(&state.pages.pin_pages_words()),
                    row.printed
                )
            };
            // The person's choice is held to the engine, not to the page.
            let mut checks = vec![
                verified("is-a-function", true, ""),
                verified("rules-hold", true, ""),
            ];
            if row.by != "person" && row.by != "agent" {
                checks.insert(0, verified("on-page", true, ""));
            }
            let mut made = decision(
                &format!("pin/{}/default", row.number),
                KIND_DEFAULT,
                crate::pins::cut(if held {
                    format!(
                        "Which function does pin {} of {} take by default?",
                        row.number, state.part
                    )
                } else {
                    // Open, so unanswered: what was read stands as the
                    // candidate with its page, and the question says why it
                    // was not written.
                    format!(
                        "Which function does pin {} of {} take by default? Not written: {note}",
                        row.number, state.part
                    )
                }),
                Answer {
                    value: value.clone(),
                    by: row.by.clone(),
                    why: crate::pins::cut(why),
                    verified: checks,
                    confidence: if row.by == "model" {
                        Confidence::Medium
                    } else {
                        Confidence::High
                    },
                    usage: Usage::default(),
                    revision: state.revision,
                },
                // The person's answer is settled too (`Person` is waiting for
                // them); its method says whose it is.
                if held { Status::Settled } else { Status::Open },
            );
            if !held {
                made.answer = None;
            }
            // What was read stands as the candidate; the person's choice,
            // where it differs, is the answer.
            let read = if row.by == "person" || row.by == "agent" {
                row.read.clone()
            } else {
                value
            };
            made.candidates = vec![Candidate {
                value: read,
                title: crate::pins::cut(format!("{} (printed {})", row.number, row.printed)),
                evidence: vec![evidence(&state.pages, Some(row))],
            }];
            made
        })
        .collect()
}

/// The defaults are written and applied: record them and hand on.
fn settled(state: &mut State) -> Vec<Request> {
    let closed = close_item(state);
    let mut made = decisions(state, &state.modes.rows, true, "");
    let left_why = format!(
        "{} left it without a choice.",
        crate::actor_phrase(&state.modes.actor)
    );
    made.extend(decisions(state, &state.modes.left, false, &left_why));
    let mut requests = closed;
    requests.extend(crate::pins::records(made));
    let set = state
        .modes
        .rows
        .iter()
        .filter(|r| !r.default.is_empty())
        .count();
    let work = &mut state.modes;
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    work.set = work.set.saturating_add(count(set));
    work.none = work.none.saturating_add(count(work.rows.len() - set));
    work.left_n = work.left_n.saturating_add(count(work.left.len()));
    // On to the next chunk; the ledger holds each pin's default with its
    // page, and the stage's one line counts them all.
    requests.extend(advance(state));
    requests
}

/// A refusal: back to the model with why while the policy allows, else
/// nothing is written. The person's choices are not the model's to
/// answer: the item shows again with the engine's words beside them.
fn again(state: &mut State, why: String) -> Vec<Request> {
    state.modes.note = why.clone();
    if state.modes.by_person {
        state.modes.refused = why;
        return vec![item(state, state.modes.item)];
    }
    if state.modes.attempt < state.modes.attempts {
        state.modes.attempt += 1;
        ask(state, "mode-read", Phase::Modes)
    } else {
        give_up(state, &why)
    }
}

/// No default is written: what an earlier answer wrote into the working
/// document is taken back first; then the person is asked, where the
/// policy says so, else the decisions stay open with why.
fn give_up(state: &mut State, why: &str) -> Vec<Request> {
    state.modes.note = why.to_string();
    if state.modes.by_person {
        // The person's choices: the item shows again with why.
        state.modes.refused = why.to_string();
        return vec![item(state, state.modes.item)];
    }
    if state.modes.written.is_empty() {
        unsettled(state)
    } else {
        ask(state, "mode-clear", Phase::Modes)
    }
}

/// Nothing written and the model done: to the person once, where the
/// policy says so; else the decisions are recorded open, the item (if
/// any) is closed, and the run goes on.
fn unsettled(state: &mut State) -> Vec<Request> {
    if state.modes.ask && !state.modes.asked && !state.modes.rows.is_empty() {
        state.modes.asked = true;
        state.modes.shown = state.modes.rows.clone();
        let requests = ask(state, "mode-ask", Phase::Modes);
        // The item stays open while the person chooses (`Waits::Open`).
        state.modes.item = state.open.last().map_or(0, |o| o.id);
        return requests;
    }
    let why = state.modes.note.clone();
    let mut open = if state.modes.rows.is_empty() && state.modes.left.is_empty() {
        vec![crate::Decision {
            id: "pin/defaults".into(),
            kind: KIND_DEFAULT.into(),
            question: question(state),
            candidates: Vec::new(),
            answer: None,
            status: Status::Open,
        }]
    } else {
        decisions(state, &state.modes.rows, false, &why)
    };
    let left_why = format!(
        "{} left it without a choice.",
        crate::actor_phrase(&state.modes.actor)
    );
    open.extend(decisions(state, &state.modes.left, false, &left_why));
    let mut requests = close_item(state);
    requests.extend(crate::pins::records(open));
    let work = &mut state.modes;
    work.open_n = work.open_n.saturating_add(1);
    work.left_n = work
        .left_n
        .saturating_add(u32::try_from(work.left.len()).unwrap_or(u32::MAX));
    work.why = why;
    requests.extend(advance(state));
    requests
}

/// The defaults item closed, when it is open.
fn close_item(state: &mut State) -> Vec<Request> {
    let id = core::mem::take(&mut state.modes.item);
    if id == 0 {
        return Vec::new();
    }
    state.open.retain(|o| o.id != id);
    vec![Request::Close { id }]
}

/// One pin in the defaults item.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct AskPin {
    heading: String,
    /// The engine's words on the person's choice for this pin; empty
    /// until one is refused.
    check: String,
    options: Vec<AskOption>,
}

/// One choice of a pin's default: one of its functions, or none.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct AskOption {
    value: String,
    title: String,
    evidence: Vec<Evidence>,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Ask {
    title: String,
    summary: String,
    pins: Vec<AskPin>,
    /// The pin table's page, beside the choices.
    source: Evidence,
}

/// The defaults item, shown first or again under its id with new data.
fn item(state: &State, id: u32) -> Request {
    Request::Item {
        id,
        layout: LAYOUT.into(),
        data: ask_data(state),
        waits: sparksmith_generator_sdk::step::wire::Waits::Open,
        place: crate::PLACE_CHAT.into(),
    }
}

/// Whether the engine's words `refused` are about pin `row`: they name
/// its row, or the default the person chose for it, as whole words. When
/// they name no pin, they are about every pin chosen.
fn about(refused: &str, row: &Stated, choice: Option<&String>, any: bool) -> bool {
    if refused.is_empty() || choice.is_none() {
        return false;
    }
    !any || stated(refused, &crate::pins::row_key(&row.number))
        || choice.is_some_and(|c| !c.is_empty() && stated(refused, c))
}

/// The defaults item's data: each pin left open with the functions to
/// choose from (the one read first, with what the table prints), why it
/// is open, the engine's words beside a choice it refused, and the pin
/// table's page beside them.
fn ask_data(state: &State) -> String {
    let why = crate::pins::cut(state.modes.note.clone());
    let refused = crate::pins::cut(state.modes.refused.clone());
    let choice = |at: usize| state.modes.choices.get(&format!("{CHOICE}/{at}"));
    // Do the words name any pin in particular?
    let any = state.modes.shown.iter().enumerate().any(|(at, row)| {
        !refused.is_empty()
            && (stated(&refused, &crate::pins::row_key(&row.number))
                || choice(at).is_some_and(|c| !c.is_empty() && stated(&refused, c)))
    });
    let pins = state
        .modes
        .shown
        .iter()
        .enumerate()
        .map(|(at, row)| {
            let key = crate::pins::row_key(&row.number);
            let mut labels = state
                .modes
                .pins
                .iter()
                .find(|p| p.row == key)
                .map(|p| p.functions.clone())
                .unwrap_or_default();
            if !row.default.is_empty() && !labels.contains(&row.default) {
                labels.insert(0, row.default.clone());
            }
            let mut options: Vec<AskOption> = labels
                .into_iter()
                .map(|label| {
                    let read = label == row.default;
                    AskOption {
                        title: if read {
                            format!("{label} (read)")
                        } else {
                            label.clone()
                        },
                        evidence: if read {
                            vec![evidence(&state.pages, Some(row))]
                        } else {
                            Vec::new()
                        },
                        value: label,
                    }
                })
                .collect();
            options.push(AskOption {
                value: NO_DEFAULT.into(),
                title: if row.default.is_empty() {
                    "None: a state at reset (read)".into()
                } else {
                    "None: a state at reset".into()
                },
                evidence: if row.default.is_empty() {
                    vec![evidence(&state.pages, Some(row))]
                } else {
                    Vec::new()
                },
            });
            AskPin {
                heading: crate::pins::cut(format!(
                    "Pin {}: the table prints {}",
                    row.number, row.printed
                )),
                check: if about(&refused, row, choice(at), any) {
                    format!("Refused: {refused}")
                } else {
                    String::new()
                },
                options,
            }
        })
        .collect();
    json(&Ask {
        title: crate::pins::cut(format!("Default functions of {}", state.part)),
        summary: crate::pins::cut(if refused.is_empty() {
            format!(
                "These defaults are not written: {why} Choose each pin's default as {} gives it, or leave them open.",
                state.pages.pin_pages_words()
            )
        } else {
            format!("The engine refuses these choices: {refused} Choose again, or leave them open.")
        }),
        pins,
        source: evidence(&state.pages, state.modes.shown.first()),
    })
}

/// What the item sends, as the host gives it.
#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Chosen {
    #[serde(default)]
    chosen: BTreeMap<String, Vec<String>>,
}

/// The defaults item's actions.
const APPLY: &str = "apply";
const LEAVE: &str = "leave";

/// Something the person did in the defaults item: a choice is kept;
/// `apply` writes each pin they chose a default for, as theirs, through
/// the same engine checks (refused, the item shows again with why); a pin
/// without a choice stays open. `leave` leaves them all open.
#[cfg(test)]
pub fn input(state: &mut State, action: &str, values: &str) -> Vec<Request> {
    input_by(state, action, values, "person")
}

pub fn input_by(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    state.modes.actor = crate::respondent(actor).into();
    let chosen: Chosen = decode!(state, values, "the respondent's answer");
    for (part, values) in chosen.chosen {
        if let Some(value) = values.into_iter().next()
            && part.starts_with(CHOICE)
        {
            state.modes.choices.insert(part, value);
        }
    }
    match action {
        LEAVE => {
            let msg = format!("{} left them open.", crate::actor_phrase(actor));
            state.modes.note = msg.clone();
            state.modes.rows = state.modes.shown.clone();
            state.modes.left.clear();
            state.modes.by_person = false;
            give_up(state, &msg)
        }
        APPLY => apply_choices(state, actor),
        // A choice changed: kept until Apply.
        _ => Vec::new(),
    }
}

/// The respondent's choices as the rows to write. When Apply is clicked
/// without changing any option, apply each pin's `(read)` recommendation if it
/// is valid on that pin (and not already refused); if nothing can be applied,
/// leave the pins open with the reason rather than looping on the same item.
fn apply_choices(state: &mut State, actor: &str) -> Vec<Request> {
    let by = crate::respondent(actor);
    let mut rows = Vec::new();
    let mut left = Vec::new();
    for (at, row) in state.modes.shown.iter().enumerate() {
        match state.modes.choices.get(&format!("{CHOICE}/{at}")) {
            Some(value) => rows.push(Stated {
                number: row.number.clone(),
                printed: row.printed.clone(),
                default: value.clone(),
                by: by.into(),
                read: if row.default.is_empty() {
                    "none".into()
                } else {
                    row.default.clone()
                },
                page: row.page,
            }),
            None => left.push(row.clone()),
        }
    }
    if rows.is_empty() && state.modes.refused.is_empty() {
        left.clear();
        for row in &state.modes.shown {
            let key = crate::pins::row_key(&row.number);
            let valid_read = row.default.is_empty()
                || state
                    .modes
                    .pins
                    .iter()
                    .find(|p| p.row == key)
                    .is_some_and(|p| p.functions.contains(&row.default));
            if valid_read {
                rows.push(Stated {
                    number: row.number.clone(),
                    printed: row.printed.clone(),
                    default: row.default.clone(),
                    by: by.into(),
                    read: if row.default.is_empty() {
                        "none".into()
                    } else {
                        row.default.clone()
                    },
                    page: row.page,
                });
            } else {
                left.push(row.clone());
            }
        }
    }
    if rows.is_empty() {
        // Nothing chosen and no valid recommendation left to apply: leave open
        // instead of returning an identical item in a loop.
        let why = if state.modes.refused.is_empty() {
            "no default choice was made.".into()
        } else {
            state.modes.refused.clone()
        };
        state.modes.note = why.clone();
        state.modes.rows = state.modes.shown.clone();
        state.modes.left.clear();
        state.modes.by_person = false;
        return give_up(state, &why);
    }
    state.modes.rows = rows;
    state.modes.left = left;
    state.modes.by_person = true;
    state.modes.refused.clear();
    ask(state, "mode-edit", Phase::Modes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_is_cited_on_the_page_of_the_pin_table_that_prints_it() {
        // A pin table on pages 14 and 15; the note for IO36 is on 15.
        let text = "=== page 14 ===\n45 IO36 I/O GPIO36\n=== page 15 ===\nNote: IO36 is pulled up internally within the module.\n";
        let pages = crate::rules::sections(text);
        let note = "IO36 is pulled up internally within the module";
        assert_eq!(printed_page(&pages, note), 15);
        assert_eq!(printed_page(&pages, "GPIO36"), 14);
        assert_eq!(printed_page(&pages, "not on any page"), 0);

        let pages = crate::Pages {
            pin_table: 14,
            pin_table_last: 15,
            ..crate::Pages::default()
        };
        let row = Stated {
            number: "45".into(),
            printed: note.into(),
            page: 15,
            ..Stated::default()
        };
        assert_eq!(evidence(&pages, Some(&row)).page, 15);
        // Not found: the whole range, no one page that may not print it.
        let unknown = Stated { page: 0, ..row };
        for cited in [evidence(&pages, Some(&unknown)), evidence(&pages, None)] {
            assert_eq!(
                (cited.page, cited.location.as_str()),
                (0, "pp. 14\u{2013}15 pin table")
            );
        }
        // A table on one page: that page.
        let one = crate::Pages {
            pin_table: 14,
            ..crate::Pages::default()
        };
        assert_eq!(evidence(&one, Some(&unknown)).page, 14);
    }

    #[test]
    fn a_phrase_is_found_as_whole_words_in_order() {
        let page = "PIN 4 IO4 I/O Hi-Z (pull-up). PIN 5 GPIO5 High impedance";
        assert!(stated(page, "Hi-Z"));
        assert!(stated(page, "high impedance"));
        assert!(stated(page, "pull-up"));
        assert!(!stated(page, "impedance high"));
        assert!(!stated(page, "IO"));
        assert!(!stated(page, ""));
        assert!(same("Weak Pull-Up", "weak pull-up"));
        assert!(!same("pull-up", "weak pull-up"));
    }

    /// Names a page prints joined by "/" are words of their own, and so is
    /// a name in a list or in brackets; still whole words only, never part
    /// of one. A type printed "I/O" is still found as "I/O".
    #[test]
    fn names_joined_by_a_slash_are_words_of_their_own() {
        let page =
            "IO54/MTDO 64 I/O/T. JTAG pins refer to MTDI, MTCK, MTMS, and MTDO. GPIO36 (VDD_SPI)";
        for name in [
            "IO54", "MTDO", "MTDI", "MTMS", "VDD_SPI", "GPIO36", "I/O", "I/O/T",
        ] {
            assert!(stated(page, name), "{name}");
        }
        assert!(stated(page, "IO54/MTDO"));
        for part in ["IO5", "MTD", "GPIO3", "IO"] {
            assert!(!stated(page, part), "{part} is part of a word");
        }
        // The pins' and the marking's checks read words the same way.
        assert!(crate::pins::printed(page, "MTDO"));
        assert!(crate::pins::printed(page, "I/O"));
        assert!(!crate::pins::printed(page, "IO5"));
        assert!(crate::marking::on_page(page, "IO54"));
    }

    /// The reading judged against `page` (page 1) and the reset phrases.
    fn judged(page: &str, reset: &[&str], rows: &[Read]) -> Result<Vec<Stated>, String> {
        let reset: Vec<String> = reset.iter().map(|s| (*s).to_string()).collect();
        judge(page, &reset, "page 1", rows)
    }

    fn read(number: &str, printed: &str, default: &str) -> Read {
        Read {
            number: number.into(),
            printed: printed.into(),
            default: default.into(),
        }
    }

    #[test]
    fn a_reset_phrase_is_no_default_and_a_printed_label_is_one_by_rule() -> Result<(), String> {
        let rows = judged(
            "PIN 4 IO4 Hi-Z PIN 5 GPIO5 U0TXD",
            &["Hi-Z"],
            &[
                read("4", "Hi-Z", "gpio4"),
                read("5", "U0TXD", "U0TXD"),
                read("6", "GPIO5", "gpio5_alt"),
            ],
        )?;
        assert_eq!(
            rows.iter()
                .map(|r| (r.number.as_str(), r.default.as_str(), r.by.as_str()))
                .collect::<Vec<_>>(),
            [
                ("4", "", "rule:reset-state-map"),
                ("5", "U0TXD", "rule:printed-label"),
                ("6", "gpio5_alt", "model"),
            ]
        );
        Ok(())
    }

    #[test]
    fn words_not_on_the_page_go_back_and_unknown_words_without_a_function_are_no_default() {
        let off = judged("PIN 4 IO4 Hi-Z", &["Hi-Z"], &[read("4", "Tristate", "")]);
        assert!(
            off.as_ref()
                .is_err_and(|why| why.contains("Not printed on page 1 as given: pin 4's Tristate")),
            "{off:?}"
        );
        // Words the map does not know, with no function: the model's "no
        // default", a typed answer kept as it is (the person confirms it),
        // never pressed into a function nor guessed from a near match.
        let none = judged(
            "PIN 4 IO4 Floating-ish",
            &["Hi-Z", "floating"],
            &[read("4", "Floating-ish", "")],
        );
        assert!(
            none.as_ref().is_ok_and(|rows| rows.len() == 1
                && rows[0].default.is_empty()
                && rows[0].by == "model"),
            "{none:?}"
        );
        let twice = judged(
            "PIN 4 Hi-Z",
            &["Hi-Z"],
            &[read("4", "Hi-Z", ""), read("4", "Hi-Z", "")],
        );
        assert!(twice.is_err_and(|why| why.contains("given twice")));
    }

    #[test]
    fn empty_apply_on_defaults_item_settles_read_recommendations_or_leaves_open_without_looping()
    -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.modes.item = 7;
        state.modes.pins = vec![crate::pins::Pin {
            at: 1,
            row: crate::pins::row_key("4"),
            name: "IO4".into(),
            functions: vec!["GPIO4".into(), "ADC1".into()],
            default: None,
        }];
        state.modes.shown = vec![Stated {
            number: "4".into(),
            printed: "GPIO4".into(),
            default: "GPIO4".into(),
            by: "model".into(),
            read: String::new(),
            page: 1,
        }];
        let reqs = input(&mut state, APPLY, "{}");
        assert!(
            !reqs.iter().any(|r| matches!(r, Request::Item { .. })),
            "empty apply must not loop back with an identical item: {reqs:?}"
        );
        assert_eq!(state.modes.rows.len(), 1);
        assert_eq!(state.modes.rows[0].default, "GPIO4");
        assert_eq!(state.modes.rows[0].by, "person");

        // When no valid (read) recommendation exists (or after a refusal with
        // no new choices), empty apply closes the item and leaves pins open.
        let mut invalid = crate::tests::started("EXR-6")?;
        invalid.modes.item = 9;
        invalid.modes.pins = vec![crate::pins::Pin {
            at: 1,
            row: crate::pins::row_key("4"),
            name: "IO4".into(),
            functions: vec!["GPIO4".into()],
            default: None,
        }];
        invalid.modes.shown = vec![Stated {
            number: "4".into(),
            printed: "BOGUS".into(),
            default: "BOGUS".into(),
            by: "model".into(),
            read: String::new(),
            page: 1,
        }];
        let reqs = input(&mut invalid, APPLY, "{}");
        assert!(
            !reqs.iter().any(|r| matches!(r, Request::Item { .. })),
            "unrecommended empty apply must not loop on the item: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|r| matches!(r, Request::Close { id: 9 })),
            "must close the defaults item: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn words_split_cjk_boundaries_and_unicode_quotes_while_keeping_ascii_whole_tokens() {
        // Job 127 (Aosong DHT11 p.2): ASCII pin names adjacent to CJK punctuation & text.
        let dht11 =
            "1、VDD供电3.3～5.5VDC\n2、DATA串行数据，单总线\n3、NC空脚\n4、GND接地，电源负极";
        assert!(stated(dht11, "VDD"));
        assert!(stated(dht11, "DATA"));
        assert!(stated(dht11, "NC"));
        assert!(stated(dht11, "GND"));
        assert!(stated("供电VDD引脚 （DATA）", "VDD"));
        assert!(stated("供电VDD引脚 （DATA）", "DATA"));

        // Whole-token ASCII guards must remain strict.
        assert!(!stated("PIN1 VIN1 DATA0 NTC INC", "IN"));
        assert!(!stated("PIN1 VIN1 DATA0 NTC INC", "VIN"));
        assert!(!stated("PIN1 VIN1 DATA0 NTC INC", "DATA"));
        assert!(!stated("PIN1 VIN1 DATA0 NTC INC", "NC"));

        // Jobs 047 & 146 (Bosch BME280 p.44 / BMP280 p.40): Unicode curly quotes.
        let bme = "Product number: T = \u{201C}U\u{201D}\n\u{201C}U\u{201D} is associated with BME280 (L = \u{201C}P\u{201D})";
        assert!(stated(bme, "U"));
        assert!(stated(bme, "P"));
        assert!(!stated(bme, "Z"));
        let bmp = "T = \u{201C}K\u{201D} or \u{2018}E\u{2019}";
        assert!(stated(bmp, "K"));
        assert!(stated(bmp, "E"));
    }

    #[test]
    fn rc3_b4_judged_32_defaults_over_13_pages_pretokenizes_once() -> Result<(), String> {
        // Simulates STM32F405RGT6 (0166): 13-page pin table (~50 KB) with 32 defaults in one chunk.
        let mut big_text = String::new();
        for p in 49u32..=61u32 {
            big_text.push_str(&format!("=== page {p} ===\nPin  Name  Type  I/O  Notes\n"));
            for row in 1u32..=5u32 {
                let idx = (p - 49) * 5 + row;
                big_text.push_str(&format!(
                    "{idx} PA{idx} I/O FT Alternate function TIM{row}_CH1 SPI1_SCK USART2_TX I2C1_SDA ADC123_IN{row}\n"
                ));
            }
            for filler in 0..40 {
                big_text.push_str(&format!(
                    "Table note {filler}: GPIO alternate function mapping and electrical characteristics for STM32F405xx.\n"
                ));
            }
        }
        let mut st = crate::tests::started("STMicroelectronics STM32F405RGT6")?;
        st.terminals = 64;
        st.pages.pin_table = 49;
        st.pages.pin_table_last = 61;
        st.modes.from = 1;
        st.modes.per = 40;
        st.modes.pins = (1u32..=40u32)
            .map(|n| crate::pins::Pin {
                at: n,
                row: crate::pins::row_key(&n.to_string()),
                name: format!("PA{n}"),
                functions: vec![format!("PA{n}")],
                default: None,
            })
            .collect();
        st.modes.rows = (1u32..=32u32)
            .map(|n| Stated {
                number: n.to_string(),
                printed: format!("PA{n}"),
                default: format!("PA{n}"),
                by: String::new(),
                read: String::new(),
                page: 0,
            })
            .collect();
        let reqs = super::judged(&mut st, &big_text);
        assert!(
            reqs.iter()
                .any(|r| matches!(r, Request::Call { entry, .. } if entry == "assist.pinout_edit")),
            "32 valid defaults across 13 pages must judge cleanly and advance to mode-edit: {reqs:?}"
        );
        assert_eq!(st.modes.rows.len(), 32);
        assert_eq!(st.modes.rows[0].page, 49);
        assert_eq!(st.modes.rows[31].page, 55);
        Ok(())
    }

    #[test]
    fn f3_footnote_stars_daggers_and_underscore_cell_wraps() {
        // Page-side footnote stars/daggers match clean pin names, while exact CS* still matches.
        let page = "1 NC\u{F02A} No connect\n2 NC\u{2217} No connect\n3 VDD\u{2020} Supply\n4 VSS\u{2021} Ground\n5 CS* Chip select\n6 OSC32_\nOUT Clock\n7 PC13_\r\nTAMPER Tamper\n";
        assert!(stated(page, "NC"));
        assert!(stated(page, "VDD"));
        assert!(stated(page, "VSS"));
        assert!(stated(page, "CS*"));
        assert!(stated(page, "CS"));
        assert!(stated(page, "OSC32_OUT"));
        assert!(stated(page, "PC13_TAMPER"));

        // split_trailing_footnote splits unambiguous symbols as superscript, but leaves ASCII `*` alone.
        for sym in [
            '\u{2217}', '\u{204E}', '\u{2731}', '\u{F02A}', '\u{2020}', '\u{2021}',
        ] {
            let tok = format!("NC{sym}");
            let split = split_trailing_footnote(&tok);
            assert!(
                split
                    .as_ref()
                    .is_some_and(|f| f.clean == "NC" && f.is_superscript),
                "symbol {sym:?} must split as superscript footnote: {split:?}"
            );
        }
        assert_eq!(split_trailing_footnote("CS*"), None);
        assert_eq!(split_trailing_footnote("NC*"), None);

        // RC2 (1525): U+2212 minus and U+2013 en-dash normalize to ASCII `-` in words().
        assert_eq!(words("2 \u{2212}In 3 +In"), vec!["2", "-in", "3", "+in"]);
        assert_eq!(words("2 \u{2013}In"), vec!["2", "-in"]);
        assert!(stated("2 \u{2212}In Inverting input", "-In"));
        assert!(stated("2 \u{2013}In Inverting input", "-In"));
    }
}
