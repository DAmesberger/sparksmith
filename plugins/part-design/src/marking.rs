//! The marking (`docs/design/decision-engine.md`, "Part design", step 2):
//! the text the datasheet's marking table gives the part, put on the made
//! part's 3D model, which shows it and never fabricates it.
//!
//! 1. **The page.** A rule first: an outline heading that names the
//!    marking. Else the model finds it in the outlines, held to a document
//!    that was given. A datasheet without one leaves the part unmarked.
//! 2. **The text.** The model reads the marking's lines off the page, each
//!    a row of parts: printed text, the part number, or a placeholder the
//!    part carries per unit (a date or lot code, quoted as printed:
//!    `YYWW`). Every part is held to the page: each quote must be printed
//!    there. One that is not goes back to the model with the reason, as
//!    often as the policy allows; then to the person where the policy
//!    asks, else the part stays unmarked.
//! 3. **On the model.** `library.set_marking` puts the lines on the
//!    model's marking area of the component draft, the part number as
//!    `{mpn}` and each placeholder as `{var:<name>}`, which a placed part
//!    fills in. What the engine refuses goes back to the model in its
//!    words, then to the person; refused on the person's go, the part
//!    stays unmarked.
use crate::{
    Phase, State, answer, ask, decision, json, names, open, part_number, text_map, verified,
    written,
};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Confidence, Decision, Evidence, PLACE_CHAT, Refusal, Request, Source, Status, Waits, limits,
};

/// The decision kind, as the manifest declares it.
pub const KIND_MARKING: &str = "marking.text";
/// The item that shows lines the page does not bear out
/// (`data/items/marking.json`), and its two actions.
const LAYOUT: &str = "marking";
const APPLY: &str = "apply";
const LEAVE: &str = "leave";
/// The decision's id in the ledger.
const DECISION: &str = "marking/text";

/// One part of a marking line, as the model reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Part {
    /// The words exactly as the page prints them; for a placeholder, the
    /// placeholder (`YYWW`).
    pub text: String,
    /// `text`, `part_number` or `placeholder`.
    pub kind: String,
    /// A placeholder's name, the variable a placed part fills in (`date`,
    /// `lot`).
    #[serde(default)]
    pub name: String,
}

/// One line of the marking: its parts, separated by a space.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub parts: Vec<Part>,
}

/// A page whose outline heading names the marking.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Heading {
    pub sheet: u32,
    pub page: u32,
}

/// What the marking step keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Marking {
    /// How often the model is asked (the policy's attempts), and the try.
    pub attempts: u32,
    pub attempt: u32,
    /// Whether lines the page does not bear out go to the person (the
    /// policy's `unverified` is `ask`).
    pub ask: bool,
    /// Why the last answer was refused, for the next request.
    pub note: String,
    /// The pages whose heading names the marking, as the outlines come.
    pub headings: Vec<Heading>,
    /// The marking's page, and how it was found (`rule:heading`,
    /// `rule:ordering-marking` or
    /// `model`).
    pub document: String,
    pub page: u32,
    pub found_by: String,
    /// The handle of the page's text.
    pub text: String,
    /// The lines as read, and those the page does not print.
    pub lines: Vec<Line>,
    pub missing: Vec<String>,
    /// `marked`, `unmarked`, or empty before the step ends.
    pub status: String,
    /// The person chose to mark the part with the lines as read.
    #[serde(default)]
    pub by_person: bool,
    /// The person's own artwork, when given: the marking is that.
    #[serde(default)]
    pub artwork: Option<Artwork>,
    /// The handle of the package's surfaces and the place of its top
    /// face among them: the artwork takes that face's size.
    #[serde(default)]
    pub surfaces: String,
    #[serde(default)]
    pub top: u32,
}

impl Marking {
    pub fn new(attempts: u32, ask: bool) -> Self {
        Self {
            attempts,
            ask,
            ..Self::default()
        }
    }

    pub fn with_artwork(mut self, artwork: Option<Artwork>) -> Self {
        self.by_person = artwork.is_some();
        self.artwork = artwork;
        self
    }
}

/// A file the run holds, as the host gives a `files` input that is not a
/// document: its handle, never its path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct HeldFile {
    pub title: String,
    pub handle: String,
    pub media_type: String,
    #[serde(default)]
    pub bytes: u64,
}

/// The person's artwork for the marking and its licence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Artwork {
    pub title: String,
    pub handle: String,
    pub licence: String,
}

/// The artwork input: none, or one SVG with its licence. Artwork without
/// a licence is refused before anything is asked.
pub fn artwork(files: &[HeldFile], licence: &str) -> Result<Option<Artwork>, String> {
    let file = match files {
        [] => return Ok(None),
        [file] => file,
        _ => return Err("give one artwork file".into()),
    };
    if file.media_type != "image/svg+xml" {
        return Err(format!(
            "{} is {}; the marking's artwork is an SVG",
            file.title, file.media_type
        ));
    }
    let licence = licence.trim();
    if licence.is_empty() {
        return Err(format!(
            "give the licence of {}: an SPDX id or your own terms",
            file.title
        ));
    }
    Ok(Some(Artwork {
        title: file.title.clone(),
        handle: file.handle.clone(),
        licence: licence.to_string(),
    }))
}

/// The marking stage, from [`crate::next`].
pub fn start(state: &mut State) -> Vec<Request> {
    let marking = &mut state.marking;
    marking.attempt = 1;
    marking.note.clear();
    marking.headings.clear();
    if state.root_id == 0 {
        return finish(state, "unmarked", "no part was made to mark.");
    }
    if state.component_draft == 0 {
        return ask(state, "mark-draft", Phase::Marking);
    }
    after_draft(state)
}

/// The component is drafted: the person's artwork is sized to the top
/// face, else the marking is read off the datasheet.
fn after_draft(state: &mut State) -> Vec<Request> {
    if state.marking.artwork.is_none() {
        return outlines(state);
    }
    if state.package_id == 0 {
        return finish(
            state,
            "unmarked",
            "the generator's report names no package to put the artwork on.",
        );
    }
    ask(state, "mark-surfaces", Phase::Marking)
}

/// The outlines' text, a parallel group: the rule looks for the heading.
fn outlines(state: &mut State) -> Vec<Request> {
    state.phase = Phase::Marking;
    let mut requests = Vec::new();
    for sheet in 0..state.outlines.len() {
        let entry = open(state, "mark-outline", u32::try_from(sheet).unwrap_or(0));
        requests.push(request_for(state, &entry.what, entry.id, entry.sheet));
    }
    if requests.is_empty() {
        return ask(state, "mark-page", Phase::Marking);
    }
    requests
}

/// The request an open entry of this step stands for.
pub fn request(state: &State, what: &str, id: u32, sheet: u32) -> Option<Request> {
    what.starts_with("mark-")
        .then(|| request_for(state, what, id, sheet))
}

fn request_for(state: &State, what: &str, id: u32, sheet: u32) -> Request {
    let marking = &state.marking;
    let call = |entry: &str, params: String, want: &[&str]| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    match what {
        "mark-draft" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Exact {
                id: u64,
                revision: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Closure {
                component: Exact,
            }
            call(
                "library.draft_closure",
                json(&Closure {
                    component: Exact {
                        id: state.root_id,
                        revision: state.root_revision,
                    },
                }),
                &["/outcome/ids"],
            )
        }
        "mark-outline" => Request::Data {
            id,
            file: state
                .outlines
                .get(sheet as usize)
                .cloned()
                .unwrap_or_default(),
            want: vec!["/outline".into()],
        },
        "mark-page" => Request::Model {
            id,
            prompt: "marking-page".into(),
            values: text_map(&[
                ("attempt", marking.attempt.to_string()),
                ("note", marking.note.clone()),
                ("part", state.part.clone()),
            ]),
            context: state.outlines.clone(),
            schema: "marking-page".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "mark-ordering" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", state.pages.ordering.to_string()),
            ]),
            &["/text"],
        ),
        "mark-read" => call(
            "assist.document_text",
            text_map(&[
                ("document", marking.document.clone()),
                ("pages", marking.page.to_string()),
            ]),
            &[],
        ),
        "mark-lines" => Request::Model {
            id,
            prompt: "marking".into(),
            values: text_map(&[
                ("attempt", marking.attempt.to_string()),
                ("note", marking.note.clone()),
                ("part", state.part.clone()),
                ("page", marking.page.to_string()),
            ]),
            context: vec![marking.text.clone()],
            schema: "marking".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "mark-cite" => Request::Data {
            id,
            file: marking.text.clone(),
            want: vec!["/text".into()],
        },
        "mark-check" => Request::Item {
            id,
            layout: LAYOUT.into(),
            data: check_data(state),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "mark-surfaces" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Surfaces {
                package: u64,
            }
            call(
                "library.marking_surfaces",
                json(&Surfaces {
                    package: state.package_id,
                }),
                &["/surfaces/*/on"],
            )
        }
        // "mark-set"
        _ => {
            /// The held SVG's text, which the host puts in place.
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Held<'a> {
                #[serde(rename = "$ref")]
                handle: &'a str,
                at: String,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            #[serde(tag = "item", rename_all = "snake_case")]
            enum Item<'a> {
                Text {
                    template: String,
                },
                Artwork {
                    svg: Held<'a>,
                    size_mm: Held<'a>,
                    licence: &'a str,
                },
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Input<'a> {
                items: Vec<Item<'a>>,
            }
            let item = match &marking.artwork {
                Some(artwork) => Item::Artwork {
                    svg: Held {
                        handle: &artwork.handle,
                        at: "/text".into(),
                    },
                    size_mm: Held {
                        handle: &marking.surfaces,
                        at: format!("/surfaces/{}/size", marking.top),
                    },
                    licence: &artwork.licence,
                },
                None => Item::Text {
                    template: template(&marking.lines),
                },
            };
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Set<'a> {
                expected_revision: u64,
                draft: u64,
                marking: Input<'a>,
            }
            call(
                "library.set_marking",
                json(&Set {
                    expected_revision: state.revision,
                    draft: state.component_draft,
                    marking: Input { items: vec![item] },
                }),
                &[],
            )
        }
    }
}

/// The marking's template: literal text with its braces doubled, the part
/// number as `{mpn}`, a placeholder as `{var:<name>}`; parts separated by
/// a space, lines by a line break.
pub fn template(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|line| {
            line.parts
                .iter()
                .map(|part| match part.kind.as_str() {
                    "part_number" => "{mpn}".to_string(),
                    "placeholder" => format!("{{var:{}}}", part.name),
                    _ => part.text.replace('{', "{{").replace('}', "}}"),
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The lines as the page prints them: parts separated by a space, lines
/// by ` / `.
fn as_read(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|line| {
            line.parts
                .iter()
                .map(|part| part.text.trim())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

/// A variable's name as a marking template takes it: 1 to 32 of `a-z`,
/// `0-9` and `_`.
fn var_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// What is wrong with the lines' shape, in words for the model; None when
/// nothing.
pub fn shape(part: &str, lines: &[Line]) -> Option<String> {
    if lines.is_empty() {
        return Some("Give at least one line, or page 0 when the page has no marking.".into());
    }
    for (at, line) in lines.iter().enumerate() {
        let n = at + 1;
        if line.parts.is_empty() {
            return Some(format!("Line {n} has no parts."));
        }
        for part_read in &line.parts {
            let text = part_read.text.trim();
            if text.is_empty() {
                return Some(format!("Line {n} has a part with no text."));
            }
            match part_read.kind.as_str() {
                "text" => {}
                "part_number" if names(part, text) => {}
                "part_number" => {
                    return Some(format!(
                        "Line {n}: \"{text}\" is not the part number {}; give it as text.",
                        part_number(part)
                    ));
                }
                "placeholder" if var_name(&part_read.name) => {}
                "placeholder" => {
                    return Some(format!(
                        "Line {n}: the placeholder \"{text}\" needs a name of lower-case letters, digits and _ (date, lot)."
                    ));
                }
                other => {
                    return Some(format!(
                        "Line {n}: \"{other}\" is not a kind; give text, part_number or placeholder."
                    ));
                }
            }
        }
    }
    None
}

/// Whether `quote` is printed in `text`: a single word as a word of its
/// own (a lone `Y` is not found in every word with a Y), several words
/// in order, whatever the case and the line breaks.
pub fn on_page(text: &str, quote: &str) -> bool {
    let quote = quote.trim();
    if quote.contains(char::is_whitespace) {
        return written(text, quote);
    }
    !quote.is_empty()
        && text
            .split_whitespace()
            .map(|token| {
                token.trim_matches(|c: char| {
                    matches!(
                        c,
                        ',' | ';' | ':' | '(' | ')' | '[' | ']' | '.' | '"' | '\''
                    )
                })
            })
            .any(|token| token.eq_ignore_ascii_case(quote))
}

/// The parts the page does not print, each as the model gave it.
pub fn not_printed(text: &str, lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| &line.parts)
        .filter(|part| !on_page(text, &part.text))
        .map(|part| format!("\"{}\"", part.text.trim()))
        .collect()
}

/// Whether `text` names the marking: the word the heading rule finds a
/// marking page by, which a marking heading or table prints.
pub fn names_marking(text: &str) -> bool {
    text.to_ascii_lowercase().contains("marking")
}

/// The pages whose outline heading names the marking, in `outline`'s
/// `N: heading | …` lines.
pub fn headings(outline: &str) -> Vec<u32> {
    outline
        .lines()
        .filter_map(|line| {
            let (number, head) = line.split_once(':')?;
            let page = number.trim().parse::<u32>().ok()?;
            names_marking(head).then_some(page)
        })
        .collect()
}

/// The decision as answered: the template, or `none` for a part left
/// unmarked.
fn marking_decision(state: &State, by: &str, ok: bool, why: String) -> Decision {
    let marking = &state.marking;
    let none = marking.lines.is_empty() || (by == "person" && !ok);
    let value = if none {
        "none".to_string()
    } else {
        template(&marking.lines)
    };
    let mut checks = Vec::new();
    if !marking.lines.is_empty() && by != "person" {
        checks.push(verified(
            "on-cited-page",
            ok,
            &crate::pins::cut(marking.missing.join(", ")),
        ));
    }
    decision(
        DECISION,
        KIND_MARKING,
        format!("What does the marking of {} read?", state.part),
        answer(
            &value,
            by,
            why,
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
}

/// The marking is the person's own artwork: theirs to decide, with its
/// licence.
fn artwork_decision(state: &State) -> Decision {
    let (title, licence) = state
        .marking
        .artwork
        .as_ref()
        .map(|a| (a.title.as_str(), a.licence.as_str()))
        .unwrap_or_default();
    decision(
        DECISION,
        KIND_MARKING,
        format!("What does the marking of {} read?", state.part),
        answer(
            &format!("artwork:{title}"),
            "person",
            format!("The person's own artwork {title}, under the licence {licence}."),
            Vec::new(),
            Confidence::High,
        ),
        Status::Settled,
    )
}

/// The lines the page does not bear out: asked again with the reason
/// while the policy allows; then the person where it asks, else the part
/// stays unmarked.
fn refused(state: &mut State, why: String) -> Vec<Request> {
    let marking = &mut state.marking;
    marking.note = why.clone();
    if marking.attempt < marking.attempts {
        marking.attempt += 1;
        return ask(state, "mark-lines", Phase::Marking);
    }
    if marking.ask && !marking.lines.is_empty() {
        return ask(state, "mark-check", Phase::Marking);
    }
    let mut requests = vec![Request::Record {
        decisions: vec![marking_decision(state, "model", false, why.clone())],
    }];
    requests.extend(finish(state, "unmarked", &why));
    requests
}

/// The page is known: its text is read.
fn page_found(state: &mut State, document: String, page: u32, by: &str) -> Vec<Request> {
    let marking = &mut state.marking;
    marking.document = document;
    marking.page = page;
    marking.found_by = by.into();
    ask(state, "mark-read", Phase::Marking)
}

/// A call's reply for an entry of this step.
pub fn replied(
    state: &mut State,
    what: &str,
    sheet: u32,
    handle: String,
    view: &str,
    refusal: Option<Refusal>,
) -> Vec<Request> {
    let limit = limits::EVENT_BYTES;
    match (what, refusal) {
        ("mark-draft", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Drafted {
                #[serde(rename = "/outcome/ids", default)]
                ids: Vec<u64>,
            }
            let drafted: Drafted = codec::read(view.as_bytes(), limit).unwrap_or_default();
            state.component_draft = drafted.ids.first().copied().unwrap_or(state.root_id);
            after_draft(state)
        }
        ("mark-draft", Some(refusal)) => finish(
            state,
            "unmarked",
            &format!("the made part could not be drafted: {}", refusal.message),
        ),
        ("mark-outline", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Outline {
                #[serde(rename = "/outline", default)]
                outline: String,
            }
            if refusal.is_none() {
                let read: Outline = codec::read(view.as_bytes(), limit).unwrap_or_default();
                for page in headings(&read.outline) {
                    state.marking.headings.push(Heading { sheet, page });
                }
            }
            if state.open.iter().any(|o| o.what == "mark-outline") {
                return Vec::new();
            }
            // The first heading, by document and page, whatever order
            // the outlines came in.
            let first = state
                .marking
                .headings
                .iter()
                .min_by_key(|h| (h.sheet, h.page))
                .cloned();
            match first.and_then(|h| {
                state
                    .sheets
                    .get(h.sheet as usize)
                    .map(|sheet| (sheet.title.clone(), h.page))
            }) {
                Some((document, page)) => page_found(state, document, page, "rule:heading"),
                // No heading names it: the ordering page may still print
                // it, as a column (TI's "Part marking"), before the model
                // looks through the outlines.
                None if state.pages.ordering > 0 => ask(state, "mark-ordering", Phase::Marking),
                None => ask(state, "mark-page", Phase::Marking),
            }
        }
        ("mark-ordering", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Page {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let page: Page = match refusal {
                None => codec::read(view.as_bytes(), limit).unwrap_or_default(),
                Some(_) => Page::default(),
            };
            if names_marking(&page.text) {
                // The page is read already: on to its lines.
                let marking = &mut state.marking;
                marking.document = state.pages.document.clone();
                marking.page = state.pages.ordering;
                marking.found_by = "rule:ordering-marking".into();
                marking.text = handle;
                ask(state, "mark-lines", Phase::Marking)
            } else {
                ask(state, "mark-page", Phase::Marking)
            }
        }
        ("mark-read", None) => {
            state.marking.text = handle;
            ask(state, "mark-lines", Phase::Marking)
        }
        ("mark-read", Some(refusal)) => finish(
            state,
            "unmarked",
            &format!(
                "page {} could not be read: {}",
                state.marking.page, refusal.message
            ),
        ),
        ("mark-cite", refusal) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Page {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let page: Page = match refusal {
                None => codec::read(view.as_bytes(), limit).unwrap_or_default(),
                Some(_) => Page::default(),
            };
            // The words being on the page is not enough: the page must be
            // a marking page, with a marking heading or table. A page of
            // ordering nomenclature prints the part number too.
            if !page.text.is_empty() && !names_marking(&page.text) {
                state.marking.lines.clear();
                return page_refused(
                    state,
                    format!(
                        "page {} of {} has no marking heading or table, so what it prints is not the marking on the package. Give the page that shows the marking, or page 0 when the datasheets show none.",
                        state.marking.page, state.marking.document
                    ),
                );
            }
            let missing = not_printed(&page.text, &state.marking.lines);
            state.marking.missing = missing.clone();
            if missing.is_empty() {
                let why = format!(
                    "Read off page {} of {} (found by {}); every part is printed there.",
                    state.marking.page, state.marking.document, state.marking.found_by
                );
                let mut requests = vec![Request::Record {
                    decisions: vec![marking_decision(state, "model", true, why)],
                }];
                requests.extend(ask(state, "mark-set", Phase::Marking));
                requests
            } else {
                let why = format!(
                    "Not printed on page {} as given: {}. Give each part exactly as the page prints it.",
                    state.marking.page,
                    missing.join(", ")
                );
                refused(state, why)
            }
        }
        ("mark-surfaces", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct On {
                #[serde(default)]
                surface: String,
                #[serde(default)]
                face: String,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Surfaces {
                #[serde(rename = "/surfaces/*/on", default)]
                on: Vec<On>,
            }
            let read: Surfaces = codec::read(view.as_bytes(), limit).unwrap_or_default();
            // The top face of the package's outermost body: where the
            // model's marking area is. Its size stays with the host (a
            // plugin does no arithmetic in floating point): the call
            // names it in the reply.
            let top = read
                .on
                .iter()
                .position(|on| on.surface == "face" && on.face == "top");
            match top {
                Some(at) => {
                    state.marking.surfaces = handle;
                    state.marking.top = u32::try_from(at).unwrap_or(0);
                    let mut requests = vec![Request::Record {
                        decisions: vec![artwork_decision(state)],
                    }];
                    requests.extend(ask(state, "mark-set", Phase::Marking));
                    requests
                }
                None => finish(
                    state,
                    "unmarked",
                    "the package has no top face to put the artwork on.",
                ),
            }
        }
        ("mark-surfaces", Some(refusal)) => finish(
            state,
            "unmarked",
            &format!(
                "the package's surfaces could not be read: {}",
                refusal.message
            ),
        ),
        ("mark-set", None) => finish(state, "marked", ""),
        // What the engine refuses (a line too long for a template, a
        // marking that does not fit) goes back to the model in its words,
        // then to the person; refused again on the person's go, the part
        // stays unmarked.
        ("mark-set", Some(refusal)) if state.marking.by_person => finish(
            state,
            "unmarked",
            &format!("the marking was refused: {}", refusal.message),
        ),
        ("mark-set", Some(refusal)) => {
            state.marking.missing.clear();
            refused(
                state,
                format!(
                    "The engine refused the marking: {} Give the lines so that it takes them.",
                    refusal.message
                ),
            )
        }
        _ => Vec::new(),
    }
}

/// A model answer for an entry of this step: `said` is the host's words
/// when there is none.
pub fn modelled(state: &mut State, what: &str, answers: &[String], said: String) -> Vec<Request> {
    let limit = limits::EVENT_BYTES;
    match what {
        "mark-page" => {
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Found {
                #[serde(default)]
                document: String,
                page: u32,
            }
            let Some(found) = answers
                .first()
                .and_then(|text| codec::read::<Found>(text.as_bytes(), limit).ok())
            else {
                return page_refused(state, said);
            };
            if found.page == 0 {
                let why = "the datasheet has no marking table.".to_string();
                let mut requests = vec![Request::Record {
                    decisions: vec![marking_decision(
                        state,
                        "model",
                        false,
                        "No page of the datasheets' outlines holds a marking.".into(),
                    )],
                }];
                requests.extend(finish(state, "unmarked", &why));
                return requests;
            }
            // One document given: it is the one, whatever title the model
            // wrote; the page is still held to its page count.
            let sheet = match state.sheets.as_slice() {
                [only] => Some(only.clone()),
                sheets => sheets.iter().find(|s| s.title == found.document).cloned(),
            };
            match sheet {
                None => {
                    let titles: Vec<&str> = state.sheets.iter().map(|s| s.title.as_str()).collect();
                    page_refused(
                        state,
                        format!(
                            "\"{}\" is not one of the documents given; answer with one of their titles exactly: {}.",
                            found.document,
                            titles.join(", ")
                        ),
                    )
                }
                Some(sheet) if found.page > sheet.pages => page_refused(
                    state,
                    format!(
                        "page {} is not in {}, which has pages 1 to {}.",
                        found.page, sheet.title, sheet.pages
                    ),
                ),
                Some(sheet) => page_found(state, sheet.title, found.page, "model"),
            }
        }
        "mark-lines" => {
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Read {
                lines: Vec<Line>,
            }
            let Some(read) = answers
                .first()
                .and_then(|text| codec::read::<Read>(text.as_bytes(), limit).ok())
            else {
                return refused(state, said);
            };
            if let Some(why) = shape(&state.part, &read.lines) {
                return refused(state, why);
            }
            state.marking.lines = read.lines;
            ask(state, "mark-cite", Phase::Marking)
        }
        _ => Vec::new(),
    }
}

/// The page the model gave is not one: asked again while the policy
/// allows, else the part stays unmarked.
fn page_refused(state: &mut State, why: String) -> Vec<Request> {
    let marking = &mut state.marking;
    marking.note = why.clone();
    if marking.attempt < marking.attempts {
        marking.attempt += 1;
        return ask(state, "mark-page", Phase::Marking);
    }
    finish(state, "unmarked", &format!("its page was not found: {why}"))
}

/// The person's answer in the marking item.
pub fn answered(state: &mut State, action: &str) -> Vec<Request> {
    match action {
        APPLY => {
            state.marking.by_person = true;
            let why = if state.marking.missing.is_empty() {
                format!(
                    "The person marked the part with the lines as read: {}",
                    state.marking.note
                )
            } else {
                format!(
                    "The person marked the part with the lines as read, which page {} does not print as given: {}.",
                    state.marking.page,
                    state.marking.missing.join(", ")
                )
            };
            let mut requests = vec![Request::Record {
                decisions: vec![marking_decision(state, "person", true, why)],
            }];
            requests.extend(ask(state, "mark-set", Phase::Marking));
            requests
        }
        LEAVE => {
            let why = state.marking.note.clone();
            let mut requests = vec![Request::Record {
                decisions: vec![marking_decision(
                    state,
                    "person",
                    false,
                    format!("The person left the part unmarked: {why}"),
                )],
            }];
            requests.extend(finish(state, "unmarked", "the person left it unmarked."));
            requests
        }
        // Not one of the item's actions: it is shown again.
        _ => ask(state, "mark-check", Phase::Marking),
    }
}

/// The item's data: each line as read and whether its page prints it, the
/// page beside them.
fn check_data(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row {
        line: String,
        read: String,
        state: &'static str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Check<'a> {
        decision: &'a str,
        rows: Vec<Row>,
        source: Evidence,
        summary: String,
        title: &'a str,
    }
    let marking = &state.marking;
    let rows = marking
        .lines
        .iter()
        .enumerate()
        .map(|(at, line)| {
            let read = as_read(core::slice::from_ref(line));
            let missing = line.parts.iter().any(|part| {
                marking
                    .missing
                    .contains(&format!("\"{}\"", part.text.trim()))
            });
            Row {
                line: (at + 1).to_string(),
                read,
                state: if missing { "check" } else { "ok" },
            }
        })
        .collect();
    json(&Check {
        decision: DECISION,
        rows,
        source: Evidence {
            source: Source::Document,
            reference: marking.document.clone(),
            page: marking.page,
            location: "Marking".into(),
            quote: as_read(&marking.lines),
        },
        summary: marking.note.clone(),
        title: "The marking against its page",
    })
}

/// The step's end, and the run's: `status` is `marked` or `unmarked`, with
/// why for an unmarked part.
fn finish(state: &mut State, status: &str, why: &str) -> Vec<Request> {
    state.marking.status = status.into();
    let said = if let (true, Some(artwork)) = (status == "marked", &state.marking.artwork) {
        format!("Its marking is the person's artwork {}.", artwork.title)
    } else if status == "marked" {
        format!(
            "Its marking reads {} (page {} of {}).",
            as_read(&state.marking.lines),
            state.marking.page,
            state.marking.document
        )
    } else {
        format!("It is not marked: {why}")
    };
    let status = if status == "marked" {
        crate::STATUS_DONE
    } else {
        crate::STATUS_OPEN
    };
    crate::report(state, crate::Stage::Marking.name(), status, &said);
    state.open.clear();
    crate::next(state, Some(crate::Stage::Marking))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(text: &str, kind: &str, name: &str) -> Part {
        Part {
            text: text.into(),
            kind: kind.into(),
            name: name.into(),
        }
    }

    #[test]
    fn the_template_carries_the_part_number_and_the_placeholders() {
        let lines = vec![
            Line {
                parts: vec![part("EXR-6DBVR", "part_number", "")],
            },
            Line {
                parts: vec![part("X6{", "text", ""), part("YYWW", "placeholder", "date")],
            },
        ];
        assert_eq!(template(&lines), "{mpn}\nX6{{ {var:date}");
        assert_eq!(as_read(&lines), "EXR-6DBVR / X6{ YYWW");
    }

    #[test]
    fn a_quote_is_on_the_page_as_a_word_or_as_words_in_order() {
        let page = "DEVICE MARKING EXR-6DBVR: X6 YYWW (date code)";
        assert!(on_page(page, "YYWW"));
        assert!(on_page(page, "x6"));
        assert!(on_page(page, "date code"));
        assert!(!on_page(page, "Y"));
        assert!(!on_page(page, "YWW"));
        assert!(!on_page(page, "LLLL"));
        assert!(!on_page(page, " "));
    }

    #[test]
    fn the_lines_shape_is_held_before_the_page() {
        let part_name = "Exemplar EXR-6DBVR";
        let line = |parts| vec![Line { parts }];
        assert_eq!(
            shape(part_name, &line(vec![part("EXR-6DBVR", "part_number", "")])),
            None
        );
        assert_eq!(
            shape(part_name, &line(vec![part("YYWW", "placeholder", "date")])),
            None
        );
        assert!(shape(part_name, &[]).is_some());
        assert!(shape(part_name, &line(vec![part("EXR-7", "part_number", "")])).is_some());
        assert!(shape(part_name, &line(vec![part("YYWW", "placeholder", "Date")])).is_some());
        assert!(shape(part_name, &line(vec![part("X6", "logo", "")])).is_some());
        assert!(shape(part_name, &line(Vec::new())).is_some());
    }

    #[test]
    fn artwork_is_one_svg_with_its_licence() {
        let file = |media: &str| HeldFile {
            title: "mark.svg".into(),
            handle: "blob:3".into(),
            media_type: media.into(),
            bytes: 90,
        };
        assert_eq!(artwork(&[], ""), Ok(None));
        let given = artwork(&[file("image/svg+xml")], " CC0-1.0 ");
        assert_eq!(
            given.ok().flatten().map(|a| (a.handle, a.licence)),
            Some(("blob:3".into(), "CC0-1.0".into()))
        );
        assert!(artwork(&[file("image/svg+xml")], " ").is_err());
        assert!(artwork(&[file("image/png")], "CC0-1.0").is_err());
        assert!(artwork(&[file("image/svg+xml"), file("image/svg+xml")], "CC0-1.0").is_err());
    }

    #[test]
    fn a_heading_that_names_the_marking_gives_its_page() {
        let outline = "1: EXR-6 | Features\n7: Package Marking | Top view\n9: Ordering\n";
        assert_eq!(headings(outline), vec![7]);
        assert!(headings("1: Features\n2: Pin table\n").is_empty());
    }
}
