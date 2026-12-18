//! The marking (`docs/design/decision-engine.md`, "Part design", step 2):
//! the text the datasheet's marking table gives the part, put on the made
//! part's 3D model, which shows it and never fabricates it.
//!
//! 1. **The page**, a decision with its evidence (`marking/page`). Prefer a
//!    marking cell on the exact order row, then a unique heading. Else the model
//!    finds it in the outlines and quotes the words on it that name the
//!    marking (a heading, a table's title, a column); the page stands only
//!    if those words are printed on it. Words not printed there go back to
//!    the model; a page without text, or a page never borne out, goes to
//!    the person, who confirms it or says no page shows the marking. A
//!    datasheet without one leaves the part unmarked.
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
/// The marking page's decision, and the person's answer that no page
/// shows the marking.
const PAGE_DECISION: &str = "marking/page";
const NO_PAGE: &str = "none";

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
    /// An order table with a marking column and one matching order code.
    #[serde(default)]
    pub order_table: bool,
    /// The marking's page, and how it was found (`rule:heading`, `model`
    /// or `person`).
    pub document: String,
    pub page: u32,
    pub found_by: String,
    /// The model's evidence for its page: the words printed there that
    /// name the marking (a heading, a table's title, a column).
    #[serde(default)]
    pub quote: String,
    /// The handle of the page's text.
    pub text: String,
    /// The lines as read, and those the page does not print.
    pub lines: Vec<Line>,
    /// A fixed code and its variable suffix form one printed token.
    /// Derived only from the cited device row and package diagram.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub compact: bool,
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
    fn separator(&self) -> &'static str {
        if self.compact { "" } else { " " }
    }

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
        if state.marking.order_table {
            return page_found(
                state,
                state.pages.document.clone(),
                state.pages.ordering,
                "rule:order-table",
            );
        }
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
        "mark-held" => Request::Data {
            id,
            file: marking.text.clone(),
            want: vec!["/text".into()],
        },
        "mark-confirm" => {
            let mut asked = page_decision(state, Status::Person);
            asked.answer = None;
            let page = asked.candidates.first().map(|c| c.value.clone());
            asked
                .candidates
                .push(sparksmith_generator_sdk::step::wire::Candidate {
                    value: NO_PAGE.into(),
                    title: "No page shows the marking".into(),
                    evidence: Vec::new(),
                });
            asked.question = crate::pins::cut(format!(
                "Does page {} of {} show the marking of {}? {}",
                marking.page, marking.document, state.part, marking.note
            ));
            Request::Decide {
                id,
                decision: asked,
                recommended: page.unwrap_or_default(),
            }
        }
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
                    template: template(&marking.lines, marking.separator()),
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
/// the verified separator, lines by a line break.
pub fn template(lines: &[Line], separator: &str) -> String {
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
                .join(separator)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The lines as the page prints them: parts separated by the verified separator, lines
/// by ` / `.
fn as_read(lines: &[Line], separator: &str) -> String {
    lines
        .iter()
        .map(|line| {
            line.parts
                .iter()
                .map(|part| part.text.trim())
                .collect::<Vec<_>>()
                .join(separator)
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
    // The words as every page check reads them ([`crate::modes::stated`]).
    crate::modes::stated(text, quote)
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

/// Prefer a marking column on the actual orderable row to a heading
/// mentioning marking conventions several pages later. Exclude the order
/// code itself from the words allowed as marking evidence.
pub(super) fn order_row<'a>(page: &'a str, number: &str) -> Option<&'a str> {
    if !number.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let lower = page.to_ascii_lowercase();
    if !lower.contains("marking") {
        return None;
    }
    // The printed column order defines which cell is evidence. A legend,
    // a package suffix match or a second row is never enough to choose.
    #[derive(Clone, Copy)]
    enum Columns {
        Temperature,
        Package,
        Packing,
        TopSide,
    }
    let mut columns = None;
    let mut found = None;
    let mut lines = page.lines().peekable();
    while let Some(line) = lines.next() {
        if line.to_ascii_lowercase().contains("marking") {
            let heading = line
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            if heading.contains("op temp (°c) part marking")
                && lower.contains("orderable part number")
            {
                columns = Some(Columns::Temperature);
            } else if heading.starts_with("order code marking package weight ") {
                columns = Some(Columns::Package);
            } else if heading.ends_with("part number marking id packing") {
                columns = Some(Columns::Packing);
            } else if heading.ends_with("product number top side marking") {
                columns = Some(Columns::TopSide);
            }
            continue;
        }
        let Some(layout) = columns else { continue };
        let mut fields = line.split_whitespace();
        let Some(at) = fields.position(|field| field.eq_ignore_ascii_case(number)) else {
            continue;
        };
        // In first-column layouts the same token can be the marking
        // of another ordering variant. It does not identify that row.
        if at != 0 && matches!(layout, Columns::Temperature | Columns::Package) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let mark = match layout {
            Columns::Temperature => {
                let mark = fields.next_back()?;
                let high = fields.next_back()?.parse::<i32>().ok()?;
                if fields.next_back()? != "to" || fields.next_back()?.parse::<i32>().ok()? > high {
                    return None;
                }
                mark
            }
            Columns::Package => {
                // A numbered footnote may follow the order code.
                let first = fields.next()?;
                let mark = if first
                    .strip_prefix('(')
                    .and_then(|v| v.strip_suffix(')'))
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
                {
                    fields.next()?
                } else {
                    first
                };
                fields.next()?; // Package.
                // The package must be followed by the printed weight.
                // A split marking or an alternative shifts these columns.
                if !fields.next()?.as_bytes().first()?.is_ascii_digit() {
                    return None;
                }
                mark
            }
            Columns::Packing => {
                let mark = fields.next()?;
                // Packing starts with a quantity and can include spaces
                // (e.g. "3000/Tape & Reel"). Require the quantity so a
                // second marking option cannot masquerade as packing.
                if !fields.next()?.as_bytes().first()?.is_ascii_digit() {
                    return None;
                }
                mark
            }
            Columns::TopSide => {
                let mark = fields.next()?;
                // A single token on the next line can be the rest of a
                // wrapped code. Leave it to review instead of truncating it.
                if fields.next().is_some()
                    || lines
                        .peek()
                        .is_some_and(|s| s.split_whitespace().count() == 1)
                {
                    return None;
                }
                mark
            }
        };
        if mark.len() > 32 || !mark.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        found = Some(mark);
    }
    found
}

/// The pages whose outline heading names the marking, in `outline`'s
/// `N: heading | …` lines.
pub fn headings(outline: &str) -> Vec<u32> {
    outline
        .lines()
        .filter_map(|line| {
            let (number, head) = line.split_once(':')?;
            let page = number.trim().parse::<u32>().ok()?;
            head.to_ascii_lowercase()
                .contains("marking")
                .then_some(page)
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
        template(&marking.lines, marking.separator())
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

/// The page stands on its evidence: recorded, then its lines are read.
fn page_settled(state: &mut State) -> Vec<Request> {
    let mut requests = vec![Request::Record {
        decisions: vec![page_decision(state, Status::Settled)],
    }];
    requests.extend(ask(state, "mark-lines", Phase::Marking));
    requests
}

/// `marking/page`: which page shows the marking, with its evidence (the
/// outline heading, the model's quote held to the page, or the person).
fn page_decision(state: &State, status: Status) -> Decision {
    let marking = &state.marking;
    let (why, checks) = match marking.found_by.as_str() {
        "rule:order-table" => (
            format!(
                "Page {} lists the order code and a part marking column.",
                marking.page
            ),
            Vec::new(),
        ),
        "rule:heading" => (
            format!(
                "The outline heading of page {} names the marking.",
                marking.page
            ),
            Vec::new(),
        ),
        "person" => (
            format!("Confirmed by the person: {}", marking.note),
            vec![verified("person", true, "")],
        ),
        _ => (
            format!(
                "Page {} prints \"{}\", which names the marking.",
                marking.page, marking.quote
            ),
            vec![verified("on-page", status == Status::Settled, "")],
        ),
    };
    let value = format!("page {} of {}", marking.page, marking.document);
    let mut made = decision(
        PAGE_DECISION,
        KIND_MARKING,
        crate::pins::cut(format!("Which page shows the marking of {}?", state.part)),
        answer(
            &value,
            &marking.found_by,
            crate::pins::cut(why),
            checks,
            if status == Status::Settled {
                Confidence::Medium
            } else {
                Confidence::Low
            },
        ),
        status,
    );
    made.candidates = vec![sparksmith_generator_sdk::step::wire::Candidate {
        value: value.clone(),
        title: crate::pins::cut(format!("Page {} of {}", marking.page, marking.document)),
        evidence: vec![Evidence {
            source: Source::Document,
            reference: marking.document.clone(),
            page: marking.page,
            location: "marking".into(),
            quote: crate::pins::cut(marking.quote.clone()),
        }],
    }];
    made
}

/// The model's page could not be held to its evidence: the person
/// confirms it or says no page shows the marking, where the policy asks;
/// else the part stays unmarked.
fn to_confirm(state: &mut State, why: String) -> Vec<Request> {
    state.marking.note = crate::pins::cut(why.clone());
    if state.marking.ask && state.marking.page > 0 {
        return ask(state, "mark-confirm", Phase::Marking);
    }
    let mut requests = vec![Request::Record {
        decisions: vec![page_decision(state, Status::Unverified)],
    }];
    requests.extend(finish(
        state,
        "unmarked",
        &format!("its page was not held: {why}"),
    ));
    requests
}

/// The person's answer on the marking page: the cited page, or none.
pub fn confirmed(state: &mut State, value: &str) -> Vec<Request> {
    let page = format!("page {} of {}", state.marking.page, state.marking.document);
    if value != NO_PAGE && value != page {
        // Not one of the choices: the card is shown again.
        return ask(state, "mark-confirm", Phase::Marking);
    }
    if value == NO_PAGE {
        let mut requests = vec![Request::Record {
            decisions: vec![marking_decision(
                state,
                "person",
                false,
                "The person said no page shows the marking.".into(),
            )],
        }];
        requests.extend(finish(
            state,
            "unmarked",
            "the person said no page shows the marking.",
        ));
        return requests;
    }
    state.marking.found_by = "person".into();
    page_settled(state)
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
    match (what, refusal) {
        ("mark-draft", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Drafted {
                #[serde(rename = "/outcome/ids", default)]
                ids: Vec<u64>,
            }
            let drafted: Drafted = decode!(state, view, "the engine's reply");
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
                let read: Outline = decode!(state, view, "the engine's reply");
                for page in headings(&read.outline) {
                    state.marking.headings.push(Heading { sheet, page });
                }
            }
            if state.open.iter().any(|o| o.what == "mark-outline") {
                return Vec::new();
            }
            // Multiple headings can be legends or other package variants.
            // Ask for a cited page rather than choosing by document order.
            let [heading] = state.marking.headings.as_slice() else {
                return ask(state, "mark-page", Phase::Marking);
            };
            match state
                .sheets
                .get(heading.sheet as usize)
                .map(|sheet| (sheet.title.clone(), heading.page))
            {
                Some((document, page)) => page_found(state, document, page, "rule:heading"),
                None => ask(state, "mark-page", Phase::Marking),
            }
        }
        ("mark-read", None) => {
            state.marking.text = handle;
            if state.marking.found_by == "model" {
                // The model's page stands on its evidence: the words it
                // quotes as naming the marking, printed on that page.
                ask(state, "mark-held", Phase::Marking)
            } else {
                page_settled(state)
            }
        }
        ("mark-held", refusal) => {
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
            let marking = &state.marking;
            if page.text.trim().is_empty() {
                // No text to hold the quote to: never passed silently.
                let why = format!(
                    "page {} of {} has no text to hold the words \"{}\" to.",
                    marking.page, marking.document, marking.quote
                );
                return to_confirm(state, why);
            }
            if written(&page.text, &marking.quote) {
                page_settled(state)
            } else {
                let why = format!(
                    "the words \"{}\" are not printed on page {} of {}. Give the page that shows the marking printed on the package with the words there that name it, exactly as printed, or page 0 when the datasheets show none.",
                    marking.quote, marking.page, marking.document
                );
                page_refused(state, why)
            }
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
                None => decode!(state, view, "the engine's reply"),
                Some(_) => Page::default(),
            };
            let number = part_number(&state.part);
            state.marking.compact = false;
            let missing = if state.marking.found_by == "rule:order-table" {
                // One printed cell cannot substantiate repeated tokens, a
                // different case, or a placeholder invented from that cell.
                let expected = order_row(&page.text, number);
                missing_from_cell(&state.marking.lines, expected, number)
            } else if let Some(prefix) = trace_code(&page.text, number) {
                if !matches_trace_code(&state.marking.lines, prefix) {
                    state.marking.missing = missing_from_cell(&state.marking.lines, None, number);
                    return refused(
                        state,
                        format!(
                            "Use the exact device row: give {prefix} as text followed by NN as a traceability placeholder, on one line."
                        ),
                    );
                }
                state.marking.compact = true;
                Vec::new()
            } else {
                not_printed(&page.text, &state.marking.lines)
            };
            state.marking.missing = missing.clone();
            if missing.is_empty() {
                let why = format!(
                    "Read off page {} of {}; every part is printed there.",
                    state.marking.page, state.marking.document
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
            let read: Surfaces = decode!(state, view, "the engine's reply");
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
                #[serde(default)]
                quote: String,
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
                Some(_) if found.quote.trim().is_empty() => page_refused(
                    state,
                    format!(
                        "give the words on page {} that name the marking (its heading, its table's title or its column), exactly as printed.",
                        found.page
                    ),
                ),
                Some(sheet) => {
                    state.marking.quote = found.quote.trim().to_string();
                    page_found(state, sheet.title, found.page, "model")
                }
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

/// Some device-code tables print a fixed code immediately followed by
/// a traceability field. Require the exact row, diagram and legend together.
/// Neither a nearby variant nor a sample with a real lot number is evidence.
fn trace_code<'a>(page: &'a str, number: &str) -> Option<&'a str> {
    if !page.lines().any(|line| line.trim() == "XXNN")
        || !page.to_ascii_lowercase().contains("traceability code")
    {
        return None;
    }
    let mut rows = page
        .lines()
        .skip_while(|line| {
            let mut fields = line.split_whitespace();
            !matches!((fields.next(), fields.next(), fields.next()),
                (Some(a), Some(b), None)
                    if a.eq_ignore_ascii_case("device") && b.eq_ignore_ascii_case("code"))
        })
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            fields
                .next()?
                .eq_ignore_ascii_case(number)
                .then_some(fields)
        });
    let mut row = rows.next()?;
    let prefix = row.next()?.strip_suffix("NN")?;
    (row.next().is_none()
        && rows.next().is_none()
        && prefix.len() == 2
        && prefix.bytes().all(|b| b.is_ascii_alphanumeric()))
    .then_some(prefix)
}

fn matches_trace_code(lines: &[Line], prefix: &str) -> bool {
    matches!(lines, [line] if matches!(line.parts.as_slice(), [code, suffix]
        if code.kind == "text" && code.text == prefix
            && suffix.kind == "placeholder" && suffix.text == "NN"))
}

fn missing_from_cell(lines: &[Line], expected: Option<&str>, number: &str) -> Vec<String> {
    if let [line] = lines
        && let [part] = line.parts.as_slice()
        && Some(part.text.trim()) == expected
        && (part.kind == "text" || (part.kind == "part_number" && expected == Some(number)))
    {
        return Vec::new();
    }
    lines
        .iter()
        .flat_map(|line| &line.parts)
        .map(|part| format!("\"{}\"", part.text.trim()))
        .collect()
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
    if marking.page > 0 {
        return to_confirm(state, why);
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
            let read = as_read(core::slice::from_ref(line), marking.separator());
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
            quote: as_read(&marking.lines, marking.separator()),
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
            as_read(&state.marking.lines, state.marking.separator()),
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
        assert_eq!(template(&lines, " "), "{mpn}\nX6{{ {var:date}");
        assert_eq!(as_read(&lines, " "), "EXR-6DBVR / X6{ YYWW");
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
    fn marking_evidence_belongs_to_the_exact_orderable_row() {
        let page = "Orderable part number Status\nOp temp (°C) Part marking\nEX123.A Active 0 to 70 WRONG\nEX123 Active -40 to 85 RIGHT";
        assert_eq!(order_row(page, "EX123"), Some("RIGHT"));
        assert_eq!(order_row(page, "EX12"), None);
        assert_eq!(
            order_row(&format!("{page}\nEX123 Active OTHER"), "EX123"),
            None
        );
        assert_eq!(
            order_row("Multiple part markings\nEX123 Active WRONG", "EX123"),
            None
        );
    }

    #[test]
    fn ordering_columns_disambiguate_package_and_voltage_variants() {
        let package = "Order code Marking Package Weight Base qty. Delivery mode\nEX4-S (1) U4 SOT 17 mg 3000 Tape and reel\nEX4-P (1) F FLAT 3 mg 3000 Tape and reel";
        assert_eq!(order_row(package, "EX4-S"), Some("U4"));
        assert_eq!(order_row(package, "EX4-P"), Some("F"));
        assert_eq!(
            order_row(&package.replace("U4 SOT", "U4 or W4 SOT"), "EX4-S"),
            None
        );
        let voltage = "Range  Condition  Part Number  Marking ID  Packing\n1.2V  AX1-12  A1  1000/reel\n3.3V  AX1-33  A3  1000/Tape & Reel\n5V AX1-50 B5 or C5 500/reel";
        assert_eq!(order_row(voltage, "ax1-33"), Some("A3"));
        assert_eq!(order_row(voltage, "AX1-50"), None);
        assert_eq!(order_row(voltage, "AX1"), None);
        assert_eq!(
            order_row(&format!("{voltage}\n3.3V AX1-33 B3 500/reel"), "AX1-33"),
            None
        );
    }

    #[test]
    fn top_side_marking_must_be_one_complete_cell() {
        let flash = "DENSITY PRODUCT NUMBER TOP SIDE MARKING\nS 32M EX32SIQ X32SQ\nF 32M EX32FIQ X32FQ\nB 32M EX32BIQ X32\nBQ\n";
        assert_eq!(order_row(flash, "EX32SIQ"), Some("X32SQ"));
        assert_eq!(order_row(flash, "EX32BIQ"), None);
        assert_eq!(order_row(flash, "EX32SIM"), None);
        assert_eq!(
            order_row(
                "Product number for ordering. Top Side Marking\nEX32SIQ X32SQ",
                "EX32SIQ"
            ),
            None
        );
        assert_eq!(
            order_row(
                "DENSITY PRODUCT NUMBER TOP SIDE MARKING\nS 32M EX32SIQ X32 SQ",
                "EX32SIQ"
            ),
            None
        );
    }

    #[test]
    fn a_single_marking_cell_cannot_verify_other_text_or_a_placeholder() {
        let line = |parts| vec![Line { parts }];
        let token = part("A17", "text", "");
        assert!(missing_from_cell(&line(vec![token.clone()]), Some("A17"), "EX1").is_empty());
        assert!(
            !missing_from_cell(
                &line(vec![token.clone(), token.clone()]),
                Some("A17"),
                "EX1"
            )
            .is_empty()
        );
        assert!(!missing_from_cell(&line(vec![token]), Some("a17"), "EX1").is_empty());
        assert!(
            !missing_from_cell(
                &line(vec![part("A17", "placeholder", "lot")]),
                Some("A17"),
                "EX1"
            )
            .is_empty()
        );
    }

    #[test]
    fn shared_marking_in_another_variants_last_column_is_not_an_order_code() {
        let page = "Orderable part number  Status\nOp temp (°C)  Part marking\nEX4.A Active 0 to 70 EX4\nEX4 Active 0 to 70 EX4\nEX4B Active 0 to 70 EX4";
        assert_eq!(order_row(page, "EX4"), Some("EX4"));
        assert_eq!(
            order_row(&format!("{page}\nEX4 Active 0 to 70 OTHER"), "EX4"),
            None
        );
        assert_eq!(
            order_row(&page.replace("\nEX4 Active", "\nEX5 Active"), "EX4"),
            None
        );
    }

    #[test]
    fn device_code_table_allows_column_spacing_but_not_extra_headings() {
        let page = "Device  Code\nEX4-L  ABNN\nXXNN\nNNN  Alphanumeric traceability code";
        assert_eq!(trace_code(page, "EX4-L"), Some("AB"));
        assert_eq!(
            trace_code(&page.replace("  Code", "\tCODE"), "EX4-L"),
            Some("AB")
        );
        assert_eq!(
            trace_code(&page.replace("  Code", " Code Example"), "EX4-L"),
            None
        );
    }

    #[test]
    fn traceability_is_adjacent_only_for_the_exact_device_and_pattern() {
        let page = "Device Code\nEX4-L ABNN\nEX4-H AENN\nXXNN\nNNN Alphanumeric traceability code";
        assert_eq!(trace_code(page, "EX4-L"), Some("AB"));
        assert_eq!(trace_code(page, "EX4"), None);
        assert_eq!(trace_code(&page.replace("XXNN", "XX"), "EX4-L"), None);
        assert_eq!(trace_code(&format!("{page}\nEX4-L XYNN"), "EX4-L"), None);
        let mut m = Marking::new(1, false);
        m.lines = vec![Line {
            parts: vec![
                part("AB", "text", ""),
                part("NN", "placeholder", "traceability"),
            ],
        }];
        assert!(matches_trace_code(&m.lines, "AB"));
        assert!(!matches_trace_code(&m.lines, "AE"));
        m.compact = true;
        assert_eq!(template(&m.lines, m.separator()), "AB{var:traceability}");
        assert_eq!(as_read(&m.lines, m.separator()), "ABNN");
        m.lines[0].parts = vec![part("ABNN", "text", "")];
        assert!(!matches_trace_code(&m.lines, "AB"));
    }

    #[test]
    fn competing_headings_need_a_cited_page_unless_the_order_row_is_known() -> Result<(), String> {
        let mut state = crate::tests::started("Example EX4-S")?;
        state.open.clear();
        let requests = replied(
            &mut state,
            "mark-outline",
            0,
            String::new(),
            r#"{"/outline":"1: Marking layout\n2: Marking information"}"#,
            None,
        );
        assert!(
            matches!(requests.as_slice(), [Request::Model { prompt, .. }] if prompt == "marking-page")
        );
        state.open.clear();
        state.marking.order_table = true;
        state.pages.document = "a.pdf".into();
        state.pages.ordering = 3;
        after_draft(&mut state);
        assert_eq!(state.marking.page, 3);
        assert_eq!(state.marking.found_by, "rule:order-table");
        Ok(())
    }

    #[test]
    fn a_heading_that_names_the_marking_gives_its_page() {
        let outline = "1: EXR-6 | Features\n7: Package Marking | Top view\n9: Ordering\n";
        assert_eq!(headings(outline), vec![7]);
        assert!(headings("1: Features\n2: Pin table\n").is_empty());
    }
}
