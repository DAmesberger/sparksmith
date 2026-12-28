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

/// One line of the marking: its parts and an optional explicit separator
/// (`""` for contiguous fields like `X0WA`, `" "` for space-separated, or
/// literal punctuation `"-"` / `"/"` / `"."` / `"_"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub separator: Option<String>,
}

/// A page whose outline heading names the marking.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Heading {
    pub sheet: u32,
    pub page: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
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
    /// Rendered page image handle (`assist.document_page`) for artwork-only
    /// marking diagrams whose labels are missing from extracted PDF text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    /// True once `mark-lines` has actually been read with `image` in context.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub image_read: bool,
    /// True when the accepted marking lines were established via `page_image`.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub from_image: bool,
    /// The lines as read, and those the page does not print.
    pub lines: Vec<Line>,
    /// A fixed code and its variable suffix form one printed token.
    /// Derived only from the cited device row and package diagram.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub compact: bool,
    /// Exact printed separator between adjacent parts of each marking line
    /// (`seps[line][part]` between `parts[part]` and `parts[part + 1]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seps: Vec<Vec<String>>,
    /// Reason carried across `"mark-clear"` before finishing unmarked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clear_why: String,
    /// Optional marking finish (`laser_etch`, `laser_etch_metal`, `ink_white`,
    /// `printed_label`, `engraved`) forwarded to `library.set_marking`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<String>,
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

    fn render_template(&self) -> String {
        if self.seps.len() == self.lines.len() {
            template_with_seps(&self.lines, &self.seps, self.separator())
        } else {
            template(&self.lines, self.separator())
        }
    }

    fn render_as_read(&self) -> String {
        if self.seps.len() == self.lines.len() {
            as_read_with_seps(&self.lines, &self.seps, self.separator())
        } else {
            as_read(&self.lines, self.separator())
        }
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
    marking.finish = None;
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
                state.pages.ordering_doc().to_string(),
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
        "mark-read" | "mark-override-read" => call(
            "assist.document_text",
            text_map(&[
                ("document", marking.document.clone()),
                ("pages", marking.page.to_string()),
            ]),
            if what == "mark-override-read" {
                &["/text"]
            } else {
                &[]
            },
        ),
        "mark-image" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Image<'a> {
                document: &'a str,
                page: u32,
            }
            call(
                "assist.document_page",
                json(&Image {
                    document: &marking.document,
                    page: marking.page,
                }),
                &[],
            )
        }
        "mark-lines" => Request::Model {
            id,
            prompt: "marking".into(),
            values: text_map(&[
                ("attempt", marking.attempt.to_string()),
                ("note", marking.note.clone()),
                ("part", state.part.clone()),
                ("page", marking.page.to_string()),
            ]),
            context: [marking.text.clone(), marking.image.clone()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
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
        "mark-clear" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Clear {
                expected_revision: u64,
                draft: u64,
                marking: Option<()>,
            }
            call(
                "library.set_marking",
                json(&Clear {
                    expected_revision: state.revision,
                    draft: state.component_draft,
                    marking: None,
                }),
                &[],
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
                #[serde(skip_serializing_if = "Option::is_none")]
                finish: Option<&'a str>,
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
                    template: marking.render_template(),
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
                    marking: Input {
                        items: vec![item],
                        finish: marking.finish.as_deref().filter(|f| !f.is_empty()),
                    },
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

fn template_with_seps(lines: &[Line], seps: &[Vec<String>], fallback: &str) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(li, line)| {
            let line_seps = seps.get(li);
            let mut out = String::new();
            for (pi, part) in line.parts.iter().enumerate() {
                if pi > 0 {
                    let sep = line_seps
                        .and_then(|s| s.get(pi - 1))
                        .map(String::as_str)
                        .unwrap_or(fallback);
                    out.push_str(sep);
                }
                match part.kind.as_str() {
                    "part_number" => out.push_str("{mpn}"),
                    "placeholder" => out.push_str(&format!("{{var:{}}}", part.name)),
                    _ => out.push_str(&part.text.replace('{', "{{").replace('}', "}}")),
                }
            }
            out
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

fn as_read_with_seps(lines: &[Line], seps: &[Vec<String>], fallback: &str) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(li, line)| {
            let line_seps = seps.get(li);
            let mut out = String::new();
            for (pi, part) in line.parts.iter().enumerate() {
                if pi > 0 {
                    let sep = line_seps
                        .and_then(|s| s.get(pi - 1))
                        .map(String::as_str)
                        .unwrap_or(fallback);
                    out.push_str(sep);
                }
                out.push_str(part.text.trim());
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Detect the exact printed separator between adjacent parts of each marking line
/// on `page`, honoring any explicit `line.separator`, else preserving `""` when
/// printed contiguously (e.g. `27EM`, `XXYWX`, or a compact legend diagram like
/// `PN - Part number code` + `P N W AL`), `" "` when space-separated (e.g.
/// `HC595 YM`), or literal punctuation (`-`/`/`).
fn detect_line_separators(page: &str, lines: &[Line]) -> Vec<Vec<String>> {
    lines
        .iter()
        .map(|line| {
            if line.parts.len() <= 1 {
                return Vec::new();
            }
            if let Some(sep) = &line.separator {
                return vec![sep.clone(); line.parts.len() - 1];
            }
            let concat: String = line.parts.iter().map(|p| p.text.trim()).collect();
            if !concat.is_empty() && on_page(page, &concat) {
                return vec![String::new(); line.parts.len() - 1];
            }
            if legend_diagram_is_compact(page, line) {
                return vec![String::new(); line.parts.len() - 1];
            }
            line.parts
                .windows(2)
                .map(|pair| detect_pair_separator(page, pair[0].text.trim(), pair[1].text.trim()))
                .collect()
        })
        .collect()
}

/// Detect compact SOT/small-package legend diagrams (e.g. 0009 AO3400A p. 1:
/// `PN - Part number code`, `W - Year and week code`, `A - Assembly location code`,
/// diagram line `P N W AL`; or 2745 `[placeholder("A"), text("J")]` -> `AJ`) where
/// a fixed text part appears at any position alongside 1-character uppercase
/// placeholder letters printed in a single compact row without spaces between fields.
fn legend_diagram_is_compact(page: &str, line: &Line) -> bool {
    if line.parts.len() < 2 {
        return false;
    }
    let mut fixed_idx: Option<usize> = None;
    for (idx, part) in line.parts.iter().enumerate() {
        match part.kind.as_str() {
            "text" | "part_number" => {
                if fixed_idx.is_some() {
                    return false;
                }
                fixed_idx = Some(idx);
            }
            "placeholder" => {
                let t = part.text.trim();
                if t.len() != 1 || !t.bytes().all(|b| b.is_ascii_uppercase()) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    let Some(text_idx) = fixed_idx else {
        return false;
    };
    let mut part_code_aliases: Vec<String> = Vec::new();
    let mut has_any_legend = false;
    for raw in page.lines() {
        let low = raw.to_ascii_lowercase();
        let mut toks = raw.split_whitespace();
        let Some(alias) = toks.next() else { continue };
        let Some(sep) = toks.next() else { continue };
        if !matches!(sep, "-" | "=" | ":" | "\u{2013}" | "\u{2014}") {
            continue;
        }
        if low.contains("part number code")
            || low.contains("device code")
            || low.contains("product code")
            || low.contains("marking code")
            || low.contains("type code")
        {
            has_any_legend = true;
            if (1..=4).contains(&alias.len())
                && alias.bytes().all(|b| b.is_ascii_uppercase())
                && !part_code_aliases.iter().any(|a| a == alias)
            {
                part_code_aliases.push(alias.to_ascii_uppercase());
            }
        } else if low.contains("date code")
            || low.contains("lot code")
            || low.contains("year")
            || low.contains("week")
            || low.contains("month")
            || low.contains("assembly")
            || low.contains("traceability")
        {
            has_any_legend = true;
        }
    }
    // Also allow matching the literal fixed text token itself (e.g. `"J"` in `[A, J]`)
    // when the page prints a marking legend and a compact uppercase diagram row (`A J`).
    let fixed_text = line.parts[text_idx].text.trim();
    if has_any_legend
        && (1..=4).contains(&fixed_text.len())
        && fixed_text.bytes().all(|b| b.is_ascii_uppercase())
        && !part_code_aliases.iter().any(|a| a == fixed_text)
    {
        part_code_aliases.push(fixed_text.to_ascii_uppercase());
    }
    if part_code_aliases.is_empty() {
        return false;
    }
    let expected_seqs: Vec<String> = part_code_aliases
        .into_iter()
        .map(|alias| {
            let mut seq = String::new();
            for (idx, part) in line.parts.iter().enumerate() {
                if idx == text_idx {
                    seq.push_str(&alias);
                } else {
                    seq.push_str(part.text.trim());
                }
            }
            seq
        })
        .collect();
    // Look for a short uppercase-only diagram line whose stripped letters begin
    // with one of the expected sequences (e.g. `P N W AL` -> `PNWAL`, or `A J` -> `AJ`).
    page.lines().any(|raw| {
        let toks: Vec<&str> = raw.split_whitespace().collect();
        if toks.is_empty() || toks.len() > 8 {
            return false;
        }
        if !toks
            .iter()
            .all(|t| t.len() <= 3 && t.bytes().all(|b| b.is_ascii_uppercase()))
        {
            return false;
        }
        let compact: String = toks.concat();
        expected_seqs.iter().any(|seq| compact.starts_with(seq))
    })
}

fn detect_pair_separator(page: &str, left: &str, right: &str) -> String {
    if left.is_empty() || right.is_empty() {
        return " ".into();
    }
    let joined = format!("{left}{right}");
    if on_page(page, &joined) {
        return String::new();
    }
    let low_left = left.to_ascii_lowercase();
    let low_right = right.to_ascii_lowercase();
    let mut found_punct: Option<String> = None;
    let mut found_space = false;
    for raw_line in page.lines() {
        let low = raw_line.to_ascii_lowercase();
        let mut search = 0usize;
        while let Some(rel) = low[search..].find(&low_left) {
            let start = search + rel;
            let after_left = start + low_left.len();
            let left_ok = low[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if left_ok {
                let tail = &low[after_left..];
                if let Some(rel_r) = tail.find(&low_right) {
                    let between = &tail[..rel_r];
                    let after_right = rel_r + low_right.len();
                    let right_ok = tail[after_right..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_ascii_alphanumeric());
                    if right_ok && between.len() <= 3 {
                        if between.is_empty() {
                            return String::new();
                        }
                        if between.chars().all(char::is_whitespace) {
                            found_space = true;
                        } else if matches!(between, "-" | "/" | "." | "_") && found_punct.is_none()
                        {
                            found_punct = Some(between.to_string());
                        }
                    }
                }
            }
            search = after_left;
        }
    }
    if found_space {
        " ".into()
    } else if let Some(punct) = found_punct {
        punct
    } else {
        " ".into()
    }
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
        if let Some(sep) = &line.separator
            && !matches!(sep.as_str(), "" | " " | "-" | "/" | "." | "_")
        {
            return Some(format!(
                "Line {n}: separator \"{sep}\" is not valid; give \"\", \" \", \"-\", \"/\", \".\", or \"_\"."
            ));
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
/// Before failing individual parts of a multi-part line, checks whether the
/// joined line (`separator.unwrap_or("")`) is printed on `text` as a whole word
/// (e.g. `A2YWWL`, `%%U-34A04B`, `XXXYW`, `AJ`).
pub fn not_printed(text: &str, lines: &[Line]) -> Vec<String> {
    let mut missing = Vec::new();
    for line in lines {
        if line.parts.len() > 1 {
            let sep = line.separator.as_deref().unwrap_or("");
            let joined: String = line
                .parts
                .iter()
                .map(|p| p.text.trim())
                .collect::<Vec<_>>()
                .join(sep);
            if !joined.is_empty() && on_page(text, &joined) {
                continue;
            }
        }
        for part in &line.parts {
            if !on_page(text, &part.text) {
                missing.push(format!("\"{}\"", part.text.trim()));
            }
        }
    }
    missing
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

/// The pages whose outline heading names the marking, with each heading's text.
fn headings_with_text(outline: &str) -> Vec<(u32, String)> {
    outline
        .lines()
        .filter_map(|line| {
            let (number, head) = line.split_once(':')?;
            let page = number.trim().parse::<u32>().ok()?;
            head.to_ascii_lowercase()
                .contains("marking")
                .then(|| (page, head.trim().to_string()))
        })
        .collect()
}

/// The pages whose outline heading names the marking, in `outline`'s
/// `N: heading | …` lines.
#[cfg(test)]
pub fn headings(outline: &str) -> Vec<u32> {
    headings_with_text(outline)
        .into_iter()
        .map(|(page, _)| page)
        .collect()
}

/// Collect every package family token named in `text` (so multi-package
/// headings like `"16-Lead PDIP ... 16-Lead SOIC"` are not misclassified by
/// only their first family).
fn heading_package_families(text: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        if let Some(fam) = crate::publish::package_family(tok)
            && !out.contains(&fam)
        {
            out.push(fam);
        }
    }
    out
}

/// Collect every explicit package pin-count token named in `text`.
fn heading_package_pins(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        if let Some(pins) = crate::publish::package_token_pins(tok)
            && !out.contains(&pins)
        {
            out.push(pins);
        }
    }
    out
}

/// Package-aware selection among outline headings mentioning marking:
/// only auto-selects when there is a UNIQUE marking heading in the outline AND
/// that heading does not conflict with the drafted package family or pin count.
/// Whenever multiple marking headings exist (e.g. Winbond IQ vs IM tables,
/// Microchip multi-page marking sections, onsemi device table vs generic
/// diagram) or the sole heading names another package, returns `None` so
/// `marking-page` asks explicitly.
fn choose_heading(state: &State) -> Option<&Heading> {
    let [only] = state.marking.headings.as_slice() else {
        return None;
    };
    let drafted_family = crate::publish::package_family(&state.code);
    let drafted_pins = (state.terminals > 0).then_some(state.terminals);
    let families = heading_package_families(&only.text);
    let pins = heading_package_pins(&only.text);
    if let Some(df) = drafted_family
        && !families.is_empty()
        && !families.contains(&df)
    {
        return None;
    }
    if let Some(dp) = drafted_pins
        && !pins.is_empty()
        && !pins.contains(&dp)
    {
        return None;
    }
    Some(only)
}

/// Parse an author/agent marking-page override value (`"1"`, `"page 1"`, or
/// `"page 1 of doc.pdf"`) and validate that the page exists in `state.sheets`.
fn parse_page_override(state: &State, raw: &str) -> Option<(String, u32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(NO_PAGE) {
        return None;
    }
    let rest = if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("page ") {
        trimmed[5..].trim()
    } else {
        trimmed
    };
    let (page_str, doc_opt) = if let Some(idx) = rest.to_ascii_lowercase().find(" of ") {
        (rest[..idx].trim(), Some(rest[idx + 4..].trim()))
    } else {
        (rest, None)
    };
    let page = page_str.parse::<u32>().ok()?;
    if page == 0 {
        return None;
    }
    let sheet = match doc_opt {
        Some(doc) if !doc.is_empty() => state.sheets.iter().find(|s| s.title == doc),
        _ => {
            if !state.marking.document.is_empty() {
                state
                    .sheets
                    .iter()
                    .find(|s| s.title == state.marking.document)
            } else {
                state.sheets.first()
            }
        }
    }?;
    (page <= sheet.pages).then(|| (sheet.title.clone(), page))
}

/// Strict evidence check for an author-overridden marking page: requires
/// searchable text containing explicit marking/branding terminology.
fn has_marking_evidence(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    [
        "marking diagram",
        "marking information",
        "top side marking",
        "package marking",
        "device marking",
        "part marking",
        "marking code",
        "laser mark",
        "top mark",
        "traceability code",
        "device code",
        "date code",
        "lot code",
        "marking",
    ]
    .into_iter()
    .find(|&phrase| lower.contains(phrase))
}

/// Whether `page_text` explicitly prints a text-layer marking code value
/// (e.g. `Device Marking: 358A`, `MARKING: 1AM`, `Part Marking = 27E`), as
/// opposed to a heading/caption beside a vector-artwork marking diagram.
fn has_printed_marking_value(page_text: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "device marking",
        "part marking",
        "top side marking",
        "top marking",
        "package marking",
        "marking code",
        "top mark",
        "marking",
    ];
    for line in page_text.lines() {
        let lower = line.to_ascii_lowercase();
        for prefix in PREFIXES {
            let Some(pos) = lower.find(prefix) else {
                continue;
            };
            let after = line[pos + prefix.len()..].trim_start();
            let Some(rhs) = after.strip_prefix(':').or_else(|| after.strip_prefix('=')) else {
                continue;
            };
            let rhs_tokens: Vec<&str> = rhs.split_whitespace().collect();
            let Some(&first) = rhs_tokens.first() else {
                continue;
            };
            let cleaned =
                first.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | ',' | '.' | ';'));
            let lower_first = cleaned.to_ascii_lowercase();
            // Exclude prose references like "Marking: See Figure 1" or "Marking: Top View".
            if matches!(
                lower_first.as_str(),
                "see"
                    | "refer"
                    | "figure"
                    | "fig"
                    | "diagram"
                    | "top"
                    | "bottom"
                    | "none"
                    | "n/a"
                    | "standard"
                    | "information"
                    | "laser"
            ) {
                continue;
            }
            if !cleaned.is_empty()
                && cleaned.len() <= 24
                && rhs_tokens.len() <= 4
                && cleaned
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'))
                && cleaned
                    .chars()
                    .any(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
            {
                return true;
            }
        }
    }
    false
}

/// Whether `page_text` prints a marking legend (`A = Assembly Location`,
/// `YY = Year`, `M = Date Code`, `PN - Part number code`) or standalone short
/// uppercase/alphanumeric marking-code lines (e.g. `LM393NG`, `AWL`, `YYWW`,
/// `27EM`, `X0`, `HC595 YM`), proving the marking IS present in the PDF text
/// layer rather than only in vector artwork.
fn has_marking_legend_or_code_lines(page_text: &str) -> bool {
    const LEGEND_KEYWORDS: &[&str] = &[
        "date code",
        "lot code",
        "traceability",
        "assembly",
        "wafer lot",
        "work week",
        "year",
        "week",
        "month",
        "device code",
        "part number code",
        "product code",
        "pb-free",
        "pb−free",
        "pin 1",
    ];
    for raw in page_text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        let toks: Vec<&str> = trimmed.split_whitespace().collect();
        // 1. Legend key line: `<CODE> = <meaning>` or `<CODE> - <meaning>`
        if toks.len() >= 3
            && matches!(toks[1], "=" | "-" | ":" | "\u{2013}" | "\u{2014}")
            && (1..=8).contains(&toks[0].len())
            && toks[0]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ',' | '&' | '/' | '_'))
            && LEGEND_KEYWORDS.iter().any(|kw| low.contains(kw))
        {
            return true;
        }
        // 2. Standalone short marking-code line (e.g. `LM393NG`, `AWL`, `YYWW`,
        //    `27EM`, `X0`, `HC595 YM`), excluding headings/package codes/views.
        if (1..=2).contains(&toks.len())
            && !low.contains("marking")
            && !low.contains("diagram")
            && !low.contains("generic")
            && !low.contains("case")
            && !low.contains("issue")
            && !low.contains("scale")
            && !low.contains("date")
            && !low.contains("view")
            && !low.contains("suffix")
            && !low.contains("page")
            && !low.contains("pin")
            && !low.contains("note")
            && !low.contains("figure")
            && crate::publish::package_family(trimmed).is_none()
            && toks.iter().all(|t| {
                (2..=12).contains(&t.len())
                    && t.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    && t.bytes().any(|b| b.is_ascii_uppercase())
            })
            && (toks.len() == 2
                || toks[0].bytes().any(|b| b.is_ascii_digit())
                || matches!(
                    toks[0],
                    "YYWW" | "YWW" | "ALYW" | "AYW" | "AWL" | "YWX" | "XXYWX" | "LLLL"
                ))
        {
            return true;
        }
    }
    false
}

/// Pure page-level check: returns `true` ONLY when `page_text` itself genuinely
/// lacks text-layer marking tokens (either unsearchable/scanned, or a marking
/// caption/prose page with NO printed marking value, NO ordered part number,
/// and NO text-layer marking legend/code lines).
///
/// Crucially, this NEVER depends on the model's submitted answer so a wrong or
/// invented marking (e.g. `ZZ9Q`) can never force a text page onto `page_image`.
fn marking_page_lacks_text(page_text: &str, ordered_code: &str) -> bool {
    if !crate::searchable(page_text) {
        return true;
    }
    if has_printed_marking_value(page_text) {
        return false;
    }
    if has_marking_evidence(page_text).is_none() {
        return false;
    }
    let norm = crate::publish::normalize_hyphens(ordered_code.trim());
    if !norm.is_empty() && (on_page(page_text, ordered_code) || on_page(page_text, &norm)) {
        return false;
    }
    !has_marking_legend_or_code_lines(page_text)
}

/// The decision as answered: the template, or `none` for a part left
/// unmarked.
fn marking_decision(state: &State, by: &str, ok: bool, why: String) -> Decision {
    let marking = &state.marking;
    let is_respondent = by == "person" || by == "agent";
    let none = marking.lines.is_empty() || (is_respondent && !ok);
    let value = if none {
        "none".to_string()
    } else {
        marking.render_template()
    };
    let mut checks = Vec::new();
    if !marking.lines.is_empty() && !is_respondent {
        if by == "page_image" {
            checks.push(verified(
                "page_image",
                ok,
                if ok {
                    "read_from_page_image"
                } else {
                    "read_from_page_image; unverified visual reading requires confirmation"
                },
            ));
        } else {
            checks.push(verified(
                "on-cited-page",
                ok,
                &crate::pins::cut(marking.missing.join(", ")),
            ));
        }
    }
    let mut made = decision(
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
    );
    if by == "page_image" && !none {
        made.candidates = vec![sparksmith_generator_sdk::step::wire::Candidate {
            value,
            title: crate::pins::cut(format!(
                "Page {} of {} (page_image)",
                marking.page, marking.document
            )),
            evidence: vec![Evidence {
                source: Source::Document,
                reference: marking.document.clone(),
                page: marking.page,
                location: "read_from_page_image".into(),
                quote: crate::pins::cut(marking.render_as_read()),
            }],
        }];
    }
    made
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
    requests.extend(clear_or_finish(state, &why));
    requests
}

/// The page is known: its text is read.
fn page_found(state: &mut State, document: String, page: u32, by: &str) -> Vec<Request> {
    let marking = &mut state.marking;
    marking.document = document;
    marking.page = page;
    marking.found_by = by.into();
    marking.image.clear();
    marking.image_read = false;
    marking.from_image = false;
    marking.finish = None;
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
        "agent" => (
            format!(
                "Page {} selected by the agent; prints \"{}\", which names the marking.",
                marking.page, marking.quote
            ),
            vec![verified("on-page", status == Status::Settled, "")],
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
    requests.extend(clear_or_finish(
        state,
        &format!("its page was not held: {why}"),
    ));
    requests
}

/// Clear any generator-default `{mpn}` marking on the drafted component before
/// finishing the marking stage as `unmarked`, so unverified `{mpn}` never
/// contradicts the datasheet.
fn clear_or_finish(state: &mut State, why: &str) -> Vec<Request> {
    if state.component_draft != 0 {
        state.marking.clear_why = why.to_string();
        ask(state, "mark-clear", Phase::Marking)
    } else {
        finish(state, "unmarked", why)
    }
}

/// The person's or agent's answer on the marking page: the cited page, an
/// explicit page override (verified for marking evidence), or `none`.
pub fn confirmed_by(state: &mut State, value: &str, actor: &str) -> Vec<Request> {
    let by = crate::respondent(actor);
    let who = if crate::is_agent(actor) {
        "The agent"
    } else {
        "The person"
    };
    let page = format!("page {} of {}", state.marking.page, state.marking.document);
    if value == NO_PAGE {
        let why_finish = format!(
            "{} said no page shows the marking.",
            crate::actor_phrase(actor)
        );
        let mut requests = vec![Request::Record {
            decisions: vec![marking_decision(
                state,
                by,
                false,
                format!("{who} said no page shows the marking."),
            )],
        }];
        requests.extend(clear_or_finish(state, &why_finish));
        return requests;
    }
    if value == page {
        if crate::is_agent(actor) {
            state.marking.note = "An agent cannot confirm an unverified marking page without printed evidence; give a page with marking evidence, choose 'none', or have a person confirm it.".into();
            return ask(state, "mark-confirm", Phase::Marking);
        }
        state.marking.found_by = "person".into();
        return page_settled(state);
    }
    if let Some((doc, override_page)) = parse_page_override(state, value) {
        if override_page == state.marking.page && doc == state.marking.document {
            if crate::is_agent(actor) {
                state.marking.note = "An agent cannot confirm an unverified marking page without printed evidence; give a page with marking evidence, choose 'none', or have a person confirm it.".into();
                return ask(state, "mark-confirm", Phase::Marking);
            }
            state.marking.found_by = "person".into();
            return page_settled(state);
        }
        state.marking.document = doc;
        state.marking.page = override_page;
        state.marking.found_by = by.into();
        state.marking.quote.clear();
        return ask(state, "mark-override-read", Phase::Marking);
    }
    // Not one of the choices or a valid page override: the card is shown again.
    ask(state, "mark-confirm", Phase::Marking)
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
                for (page, text) in headings_with_text(&read.outline) {
                    state.marking.headings.push(Heading { sheet, page, text });
                }
            }
            if state.open.iter().any(|o| o.what == "mark-outline") {
                return Vec::new();
            }
            let Some(heading) = choose_heading(state) else {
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
        ("mark-override-read", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Page {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let page: Page = decode!(state, view, "the engine's reply");
            if let Some(evidence) = has_marking_evidence(&page.text) {
                state.marking.text = handle;
                state.marking.quote = evidence.to_string();
                state.marking.note.clear();
                page_settled(state)
            } else {
                state.marking.note = format!(
                    "Page {} of {} does not print marking evidence.",
                    state.marking.page, state.marking.document
                );
                ask(state, "mark-confirm", Phase::Marking)
            }
        }
        ("mark-override-read", Some(refusal)) => {
            state.marking.note = format!(
                "Page {} of {} could not be read: {}",
                state.marking.page, state.marking.document, refusal.message
            );
            ask(state, "mark-confirm", Phase::Marking)
        }
        ("mark-read", None) => {
            state.marking.text = handle;
            if state.marking.found_by == "model" || state.marking.found_by == "rule:heading" {
                // Both model-cited pages and rule:heading pages must be verified
                // against the page's actual text before settling.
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
            if state.marking.found_by == "rule:heading" {
                let ordered = part_number(&state.part);
                let ordered_norm = crate::publish::normalize_hyphens(ordered);
                let prints_ordered = !page.text.trim().is_empty()
                    && !ordered_norm.is_empty()
                    && (on_page(&page.text, ordered) || on_page(&page.text, &ordered_norm));
                if prints_ordered {
                    return page_settled(state);
                }
                state.marking.document.clear();
                state.marking.page = 0;
                state.marking.text.clear();
                state.marking.found_by.clear();
                state.marking.quote.clear();
                return ask(state, "mark-page", Phase::Marking);
            }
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
        ("mark-read", Some(refusal)) => clear_or_finish(
            state,
            &format!(
                "page {} could not be read: {}",
                state.marking.page, refusal.message
            ),
        ),
        ("mark-image", None) => {
            state.marking.image = handle;
            state.marking.note = format!(
                "The marking figure on page {} of {} is not present in extracted text. Read each marking line directly from the rendered page image.",
                state.marking.page, state.marking.document
            );
            ask(state, "mark-lines", Phase::Marking)
        }
        ("mark-image", Some(refusal)) => {
            state.marking.image.clear();
            state.marking.image_read = false;
            let why = format!(
                "Not printed on page {} as given: {} (rendering page image failed: {}).",
                state.marking.page,
                state.marking.missing.join(", "),
                refusal.message
            );
            refused(state, why)
        }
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
            state.marking.seps.clear();
            let is_order_table = state.marking.found_by == "rule:order-table";
            let is_trace_table = !is_order_table && trace_code(&page.text, number).is_some();
            let missing = if is_order_table {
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
                let miss = not_printed(&page.text, &state.marking.lines);
                if miss.is_empty() {
                    state.marking.seps = detect_line_separators(&page.text, &state.marking.lines);
                }
                miss
            };
            state.marking.missing = missing.clone();
            if missing.is_empty() {
                state.marking.from_image = false;
                let why = format!(
                    "Read off page {} of {}; every part is printed there.",
                    state.marking.page, state.marking.document
                );
                let mut requests = vec![Request::Record {
                    decisions: vec![marking_decision(state, "model", true, why)],
                }];
                requests.extend(ask(state, "mark-set", Phase::Marking));
                requests
            } else if !is_order_table
                && !is_trace_table
                && marking_page_lacks_text(&page.text, number)
            {
                if state.marking.image_read && !state.marking.image.is_empty() {
                    state.marking.from_image = true;
                    state.marking.missing.clear();
                    state.marking.seps = detect_line_separators(&page.text, &state.marking.lines);
                    state.flag(
                        "marking.page_image",
                        None,
                        format!(
                            "Marking on page {} of {} was read from rendered page image (page_image; unverified visual reading requires person confirmation).",
                            state.marking.page, state.marking.document
                        ),
                    );
                    let why = format!(
                        "Read from rendered page image of page {} of {} (page_image; unverified visual reading requires confirmation).",
                        state.marking.page, state.marking.document
                    );
                    let mut requests = vec![Request::Record {
                        decisions: vec![marking_decision(state, "page_image", false, why)],
                    }];
                    requests.extend(ask(state, "mark-set", Phase::Marking));
                    requests
                } else if state.host_vision && state.marking.image.is_empty() {
                    ask(state, "mark-image", Phase::Marking)
                } else {
                    let why = format!(
                        "Not printed on page {} as given: {}. Give each part exactly as the page prints it.",
                        state.marking.page,
                        missing.join(", ")
                    );
                    refused(state, why)
                }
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
                None => {
                    clear_or_finish(state, "the package has no top face to put the artwork on.")
                }
            }
        }
        ("mark-surfaces", Some(refusal)) => clear_or_finish(
            state,
            &format!(
                "the package's surfaces could not be read: {}",
                refusal.message
            ),
        ),
        ("mark-clear", None) => {
            let why = core::mem::take(&mut state.marking.clear_why);
            finish(state, "unmarked", &why)
        }
        ("mark-clear", Some(refusal)) => {
            let why = core::mem::take(&mut state.marking.clear_why);
            finish(
                state,
                "unmarked",
                &format!(
                    "{why} (clearing default marking failed: {})",
                    refusal.message
                ),
            )
        }
        ("mark-set", None) => finish(state, "marked", ""),
        // What the engine refuses (a line too long for a template, a
        // marking that does not fit) goes back to the model in its words,
        // then to the person; refused again on the person's go, the part
        // stays unmarked.
        ("mark-set", Some(refusal)) if state.marking.by_person => clear_or_finish(
            state,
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
                requests.extend(clear_or_finish(state, &why));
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
                #[serde(default)]
                finish: Option<String>,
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
            let finish = match read
                .finish
                .as_deref()
                .map(str::trim)
                .filter(|f| !f.is_empty())
            {
                None => None,
                Some(raw) => {
                    let lower = raw.to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "laser_etch"
                            | "laser_etch_metal"
                            | "ink_white"
                            | "printed_label"
                            | "engraved"
                    ) {
                        Some(lower)
                    } else {
                        return refused(
                            state,
                            format!(
                                "finish \"{raw}\" is not valid; give laser_etch, laser_etch_metal, ink_white, printed_label, or engraved (or omit finish)."
                            ),
                        );
                    }
                }
            };
            state.marking.lines = read.lines;
            state.marking.finish = finish;
            if !state.marking.image.is_empty() {
                state.marking.image_read = true;
            }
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
    clear_or_finish(state, &format!("its page was not found: {why}"))
}

/// The person's or agent's answer in the marking item.
pub fn answered_by(state: &mut State, action: &str, actor: &str) -> Vec<Request> {
    let by = crate::respondent(actor);
    let who = if crate::is_agent(actor) {
        "The agent"
    } else {
        "The person"
    };
    match action {
        APPLY => {
            if crate::is_agent(actor) {
                state.marking.note = "An agent cannot override a refused marking check; fix the evidence, choose 'leave', or have a person confirm it.".into();
                return ask(state, "mark-check", Phase::Marking);
            }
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
            let leave_why = format!("{} left it unmarked.", crate::actor_phrase(actor));
            let mut requests = vec![Request::Record {
                decisions: vec![marking_decision(
                    state,
                    by,
                    false,
                    format!("{who} left the part unmarked: {why}"),
                )],
            }];
            requests.extend(clear_or_finish(state, &leave_why));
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
            let read = if let Some(line_seps) = marking.seps.get(at) {
                as_read_with_seps(
                    core::slice::from_ref(line),
                    core::slice::from_ref(line_seps),
                    marking.separator(),
                )
            } else {
                as_read(core::slice::from_ref(line), marking.separator())
            };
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
            quote: marking.render_as_read(),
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
            state.marking.render_as_read(),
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
                separator: None,
            },
            Line {
                parts: vec![part("X6{", "text", ""), part("YYWW", "placeholder", "date")],
                separator: None,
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
        let line = |parts| {
            vec![Line {
                parts,
                separator: None,
            }]
        };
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
        let line = |parts| {
            vec![Line {
                parts,
                separator: None,
            }]
        };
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
            separator: None,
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

    #[test]
    fn d1_marking_preserves_printed_separator_including_empty() -> Result<(), String> {
        // 0124 NUP2105L: page prints "27EM" (adjacent fixed + date placeholder, no space).
        let mut st = crate::tests::started("onsemi NUP2105LT1G")?;
        st.marking.page = 1;
        st.marking.document = "nup2105.pdf".into();
        st.marking.lines = vec![Line {
            parts: vec![part("27E", "text", ""), part("M", "placeholder", "date")],
            separator: None,
        }];
        let reqs = replied(
            &mut st,
            "mark-cite",
            0,
            String::new(),
            r#"{"/text":"=== page 1 ===\nMARKING DIAGRAM\n27EM\n27E = Specific Device Code\nM = Date Code\n"}"#,
            None,
        );
        let recorded = reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded marking decision")?;
        assert_eq!(
            recorded.answer.as_ref().map(|a| a.value.as_str()),
            Some("27E{var:date}"),
            "adjacent printed marking parts must NOT have a space inserted"
        );

        // Space-separated printed text MUST still keep the space separator!
        let mut st_sp = crate::tests::started("TI SN74HC595DR")?;
        st_sp.marking.page = 2;
        st_sp.marking.document = "hc595.pdf".into();
        st_sp.marking.lines = vec![Line {
            parts: vec![part("HC595", "text", ""), part("YM", "placeholder", "date")],
            separator: None,
        }];
        let reqs_sp = replied(
            &mut st_sp,
            "mark-cite",
            0,
            String::new(),
            r#"{"/text":"=== page 2 ===\nMARKING\nHC595 YM\nYM = Year Month\n"}"#,
            None,
        );
        let rec_sp = reqs_sp
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded space-separated marking decision")?;
        assert_eq!(
            rec_sp.answer.as_ref().map(|a| a.value.as_str()),
            Some("HC595 {var:date}"),
            "space-separated printed marking parts must keep space"
        );
        Ok(())
    }

    #[test]
    fn d2_marking_heading_prefers_drafted_package_and_supports_page_override() -> Result<(), String>
    {
        // 1. Multiple marking headings (e.g. 0204 Winbond p.78/79, 0286 Microchip p.25/26,
        //    1685 onsemi p.3/5, 0561 p.1/14) MUST ask `marking-page` rather than guessing!
        let mut st = crate::tests::started("onsemi MC34063ADG")?;
        st.code = "SOIC-8".into();
        st.terminals = 8;
        st.open.clear();
        let reqs_multi = replied(
            &mut st,
            "mark-outline",
            0,
            String::new(),
            r#"{"/outline":"1: MC34063A | SOIC-8 Marking Diagrams\n14: PDIP-8 Generic Marking Diagram"}"#,
            None,
        );
        assert!(
            matches!(reqs_multi.as_slice(), [Request::Model { prompt, .. }] if prompt == "marking-page"),
            "competing marking headings must ask marking-page: {reqs_multi:?}"
        );

        // 2. When ONLY PDIP-8 marking heading exists for a SOIC-8 part, it must NOT lock onto PDIP-8!
        let mut st_mismatch = crate::tests::started("onsemi MC34063ADG")?;
        st_mismatch.code = "SOIC-8".into();
        st_mismatch.terminals = 8;
        st_mismatch.open.clear();
        let reqs_mm = replied(
            &mut st_mismatch,
            "mark-outline",
            0,
            String::new(),
            r#"{"/outline":"14: PDIP-8 Generic Marking Diagram"}"#,
            None,
        );
        assert!(
            matches!(reqs_mm.as_slice(), [Request::Model { prompt, .. }] if prompt == "marking-page"),
            "mismatched PDIP-8 marking heading must not lock page 14 for SOIC-8: {reqs_mm:?}"
        );

        // 3. Unique non-conflicting heading whose page does NOT print the ordered code
        //    (e.g. generic marking diagram or wrong temperature table) must fall back to marking-page!
        let mut st_no_code = crate::tests::started("Winbond W25Q32JVSSIQ")?;
        st_no_code.code = "SOIC-8".into();
        st_no_code.terminals = 8;
        st_no_code.sheets = vec![crate::Sheet {
            title: "w25q32.pdf".into(),
            pages: 80,
        }];
        st_no_code.open.clear();
        let _ = replied(
            &mut st_no_code,
            "mark-outline",
            0,
            String::new(),
            r#"{"/outline":"79: Top Side Marking | SOIC-8"}"#,
            None,
        );
        assert_eq!(st_no_code.marking.page, 79);
        let reqs_read = replied(
            &mut st_no_code,
            "mark-read",
            0,
            "blob:p79".into(),
            "{}",
            None,
        );
        assert!(
            reqs_read
                .iter()
                .any(|r| matches!(r, Request::Data { file, .. } if file == "blob:p79")),
            "rule:heading page must be checked via mark-held before settling: {reqs_read:?}"
        );
        let reqs_held_miss = replied(
            &mut st_no_code,
            "mark-held",
            0,
            String::new(),
            r#"{"/text":"=== page 79 ===\nW25Q32JV-IM/JM valid part numbers:\nSOIC-8 208-mil W25Q32JVSSIM 25Q32JVSIM\n"}"#,
            None,
        );
        assert!(
            matches!(reqs_held_miss.as_slice(), [Request::Model { prompt, .. }] if prompt == "marking-page"),
            "rule:heading page without ordered code W25Q32JVSSIQ must ask marking-page: {reqs_held_miss:?}"
        );

        // Author marking-page override with strict evidence check:
        // Positive: overriding to page 1 (which prints "MARKING DIAGRAM") settles cleanly.
        let mut st_ov = crate::tests::started("onsemi MC34063ADG")?;
        st_ov.sheets = vec![crate::Sheet {
            title: "mc34063.pdf".into(),
            pages: 16,
        }];
        st_ov.marking.document = "mc34063.pdf".into();
        st_ov.marking.page = 14;
        st_ov.marking.ask = true;
        st_ov.open.clear();
        let reqs_ov = confirmed_by(&mut st_ov, "1", "agent");
        assert_eq!(st_ov.marking.page, 1);
        assert!(
            reqs_ov.iter().any(|r| matches!(r, Request::Call { entry, params, .. } if entry == "assist.document_text" && params.contains("\"pages\":\"1\""))),
            "override page 1 must trigger strict text verification: {reqs_ov:?}"
        );
        let settled_ov = replied(
            &mut st_ov,
            "mark-override-read",
            0,
            "blob:p1".into(),
            r#"{"/text":"=== page 1 ===\nSOIC-8 MARKING DIAGRAM\n34063A ALYW\n"}"#,
            None,
        );
        assert!(
            settled_ov
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "marking")),
            "verified override page with marking evidence must proceed to mark-lines: {settled_ov:?}"
        );

        // Strict negative control: overriding to page 9 (electrical specs, no marking evidence) MUST refuse!
        let mut st_ov_bad = crate::tests::started("onsemi MC34063ADG")?;
        st_ov_bad.sheets = vec![crate::Sheet {
            title: "mc34063.pdf".into(),
            pages: 16,
        }];
        st_ov_bad.marking.document = "mc34063.pdf".into();
        st_ov_bad.marking.page = 14;
        st_ov_bad.marking.ask = true;
        st_ov_bad.open.clear();
        let _ = confirmed_by(&mut st_ov_bad, "9", "agent");
        let refused_ov = replied(
            &mut st_ov_bad,
            "mark-override-read",
            0,
            "blob:p9".into(),
            r#"{"/text":"=== page 9 ===\nElectrical Characteristics\nVcc = 5.0V Icc = 2.5mA\n"}"#,
            None,
        );
        assert!(
            refused_ov.iter().any(
                |r| matches!(r, Request::Decide { decision, .. } if decision.id == "marking/page")
            ),
            "override page without marking evidence must fail closed and re-open marking/page: {refused_ov:?}"
        );
        Ok(())
    }

    #[test]
    fn d5_marking_leave_explicitly_clears_default_mpn() -> Result<(), String> {
        let mut st = crate::tests::started("TI TL081CDR")?;
        st.root_id = 1;
        st.component_draft = 42;
        st.revision = 7;
        st.marking.page = 3;
        st.marking.document = "tl081.pdf".into();
        st.marking.note = "not printed".into();
        st.open.clear();
        let reqs = answered_by(&mut st, LEAVE, "agent");
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Call { entry, params, .. }
                    if entry == "library.set_marking" && params.contains(r#""marking":null"#)
            )),
            "leaving marking unmarked must explicitly clear generator's default {{mpn}} via library.set_marking(null): {reqs:?}"
        );
        let rec = reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded leave decision")?;
        assert_eq!(rec.answer.as_ref().map(|a| a.by.as_str()), Some("agent"));
        assert!(
            !rec.answer
                .as_ref()
                .map(|a| a.why.to_ascii_lowercase())
                .unwrap_or_default()
                .contains("person"),
            "agent leave prose must not mention person"
        );
        // Completing mark-clear finishes the stage as unmarked.
        let _ = replied(&mut st, "mark-clear", 0, String::new(), "{}", None);
        assert_eq!(st.marking.status, "unmarked");
        Ok(())
    }

    #[test]
    fn b1_artwork_marking_on_text_page_falls_back_to_page_image_and_refuses_wrong_text_marking()
    -> Result<(), String> {
        // 1. Positive case: fixed-text marking ("LM" / "358N") drawn in vector artwork on a
        //    text-bearing page with marking diagram prose -> calls assist.document_page,
        //    re-reads marking from rendered image, and records explicit page_image provenance.
        let mut st = crate::tests::started("TI LM358N")?;
        st.host_vision = true;
        st.root_id = 1;
        st.component_draft = 42;
        st.revision = 7;
        st.marking.attempts = 3;
        st.marking.attempt = 1;
        st.marking.document = "lm358.pdf".into();
        st.marking.page = 1;
        st.marking.text = "blob:lm358_p1_text".into();
        st.marking.found_by = "rule:heading".into();
        st.marking.lines = vec![
            Line {
                parts: vec![Part {
                    text: "LM".into(),
                    kind: "text".into(),
                    name: String::new(),
                }],
                separator: None,
            },
            Line {
                parts: vec![Part {
                    text: "358N".into(),
                    kind: "text".into(),
                    name: String::new(),
                }],
                separator: None,
            },
        ];
        st.open.clear();

        let artwork_page_text = r#"{"/text":"=== page 1 ===\nLM358 Dual Operational Amplifier\nPackage Marking Information (PDIP-8)\nFigure 12. Top View Marking Diagram\nPin 1 indicator dot at bottom left corner. Body dimensions in millimeters.\n"}"#;
        let reqs = replied(
            &mut st,
            "mark-cite",
            0,
            String::new(),
            artwork_page_text,
            None,
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Call { entry, params, .. }
                    if entry == "assist.document_page" && params.contains("\"page\":1")
            )),
            "artwork-only marking figure on text page must trigger assist.document_page: {reqs:?}"
        );

        // Host renders page 1 image -> workflow asks mark-lines with image handle in context.
        let reqs_img = replied(
            &mut st,
            "mark-image",
            0,
            "blob:lm358_p1_img".into(),
            "{}",
            None,
        );
        assert!(
            reqs_img.iter().any(|r| matches!(
                r,
                Request::Model { prompt, context, .. }
                    if prompt == "marking" && context.iter().any(|c| c == "blob:lm358_p1_img")
            )),
            "mark-lines must receive rendered page image handle in context: {reqs_img:?}"
        );

        // Model reads "LM" / "358N" from the rendered page image -> mark-cite stores it as
        // Unverified (ok: false, Confidence::Low, by: page_image) with draft review flag.
        let _ = modelled(
            &mut st,
            "mark-lines",
            &[r#"{"lines":[{"parts":[{"text":"LM","kind":"text"}]},{"parts":[{"text":"358N","kind":"text"}]}]}"#.into()],
            String::new(),
        );
        let reqs_ok = replied(
            &mut st,
            "mark-cite",
            0,
            String::new(),
            artwork_page_text,
            None,
        );
        let rec = reqs_ok
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or_else(|| format!("expected recorded page_image marking decision: {reqs_ok:?}"))?;
        assert_eq!(
            rec.status,
            Status::Unverified,
            "page_image marking must stay Unverified"
        );
        let ans = rec
            .answer
            .as_ref()
            .ok_or("expected answer on marking decision")?;
        assert_eq!(
            ans.by, "page_image",
            "marking decision must record by: page_image (never person)"
        );
        assert_eq!(
            ans.confidence,
            Confidence::Low,
            "page_image marking must be Low confidence"
        );
        assert!(
            ans.verified.iter().any(|v| v.by == "page_image" && !v.ok),
            "page_image marking check must record ok: false until confirmed: {:?}",
            ans.verified
        );
        assert!(
            st.review_notes
                .iter()
                .any(|n| n.code == "marking.page_image" && n.message.contains("page_image")),
            "draft review metadata must record marking.page_image flag: {:?}",
            st.review_notes
        );
        assert!(
            reqs_ok.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.set_marking")
            ),
            "page_image marking must still store its lines on the draft while flagged unverified: {reqs_ok:?}"
        );

        // 2. Strict negative control: page prints explicit text marking ("Device Marking: 358A")
        //    OR marking diagram text (2412 LM393NG p. 6), model submits invented "ZZ9Q" repeatedly ->
        //    MUST refuse on every try without ever falling back to assist.document_page!
        let mut st_neg = crate::tests::started("onsemi LM393NG")?;
        st_neg.host_vision = true;
        st_neg.marking.attempts = 3;
        st_neg.marking.attempt = 1;
        st_neg.marking.document = "lm393.pdf".into();
        st_neg.marking.page = 6;
        st_neg.marking.text = "blob:lm393_p6_text".into();
        st_neg.marking.lines = vec![Line {
            parts: vec![Part {
                text: "ZZ9Q".into(),
                kind: "text".into(),
                name: String::new(),
            }],
            separator: None,
        }];
        st_neg.open.clear();
        let lm393_p6 = r#"{"/text":"=== page 6 ===\nMARKING DIAGRAMS\nA = Assembly Location\nWL = Wafer Lot\nYY = Year\nWW = Work Week\nLM393NG\nAWL\nYYWW\n"}"#;
        for attempt in 1..=3 {
            let reqs_neg = replied(&mut st_neg, "mark-cite", 0, String::new(), lm393_p6, None);
            assert!(
                !reqs_neg.iter().any(
                    |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
                ),
                "attempt {attempt}: text-bearing marking page (2412 p. 6) must NEVER fall back to assist.document_page: {reqs_neg:?}"
            );
            assert!(
                !reqs_neg.iter().any(|r| matches!(r, Request::Call { entry, .. } if entry == "library.set_marking" && !params_is_clear(r))),
                "attempt {attempt}: invented ZZ9Q must NEVER be written via library.set_marking: {reqs_neg:?}"
            );
        }
        assert!(
            st_neg
                .marking
                .note
                .contains("Not printed on page 6 as given"),
            "wrong marking ZZ9Q on text page must be strictly refused: {}",
            st_neg.marking.note
        );
        Ok(())
    }

    fn params_is_clear(req: &Request) -> bool {
        matches!(req, Request::Call { entry, params, .. } if entry == "library.set_marking" && params.contains(r#""marking":null"#))
    }

    #[test]
    fn rc2_d1_ao3400a_explicit_separator_and_legend_diagram_compact_and_d5_page_zero()
    -> Result<(), String> {
        // 1. 0009 AO3400A p. 1: auto-detects compact separator from `PN - Part number code` + `P N W AL`.
        let ao3400a_p1 = r#"{"/text":"=== page 1 ===\nAO3400A X0\nSOT-23 PACKAGE MARKING DESCRIPTION\nNOTE:\nPN - Part number code\nW - Year and week code\nA - Assembly location code\nL&T - Assembly lot code\nP N W AL\nT\n"}"#;
        let mut st_auto = crate::tests::started("Alpha & Omega Semiconductor AO3400A")?;
        st_auto.marking.page = 1;
        st_auto.marking.document = "ao3400a.pdf".into();
        let _ = modelled(
            &mut st_auto,
            "mark-lines",
            &[r#"{"lines":[{"parts":[{"kind":"text","text":"X0"},{"kind":"placeholder","name":"date","text":"W"},{"kind":"placeholder","name":"assembly_location","text":"A"}]}]}"#.into()],
            String::new(),
        );
        let reqs_auto = replied(
            &mut st_auto,
            "mark-cite",
            0,
            String::new(),
            ao3400a_p1,
            None,
        );
        let rec_auto = reqs_auto
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded AO3400A auto-compact marking decision")?;
        assert_eq!(
            rec_auto.answer.as_ref().map(|a| a.value.as_str()),
            Some("X0{var:date}{var:assembly_location}"),
            "0009 AO3400A must not insert spaces between X0, date, and assembly_location"
        );

        // 2. Explicit `separator: ""` in marking answer schema is honored directly.
        let mut st_exp = crate::tests::started("Alpha & Omega Semiconductor AO3400A")?;
        st_exp.marking.page = 1;
        st_exp.marking.document = "ao3400a.pdf".into();
        let _ = modelled(
            &mut st_exp,
            "mark-lines",
            &[r#"{"lines":[{"separator":"","parts":[{"kind":"text","text":"X0"},{"kind":"placeholder","name":"date","text":"W"},{"kind":"placeholder","name":"assembly_location","text":"A"}]}]}"#.into()],
            String::new(),
        );
        let reqs_exp = replied(
            &mut st_exp,
            "mark-cite",
            0,
            String::new(),
            r#"{"/text":"=== page 1 ===\nMARKING\nX0\nW\nA\n"}"#,
            None,
        );
        let rec_exp = reqs_exp
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded explicit-separator marking decision")?;
        assert_eq!(
            rec_exp.answer.as_ref().map(|a| a.value.as_str()),
            Some("X0{var:date}{var:assembly_location}"),
            "explicit separator:\"\" must join marking parts contiguously"
        );

        // 3. D5: answering page 0 ("no marking page") must clear generator default {mpn}!
        let mut st_p0 = crate::tests::started("TI DEMO-IC")?;
        st_p0.root_id = 1;
        st_p0.component_draft = 42;
        st_p0.revision = 7;
        st_p0.open.clear();
        let reqs_p0 = modelled(
            &mut st_p0,
            "mark-page",
            &[r#"{"document":"","page":0,"quote":""}"#.into()],
            String::new(),
        );
        assert!(
            reqs_p0.iter().any(params_is_clear),
            "answering page 0 (no marking page) must call library.set_marking(null): {reqs_p0:?}"
        );
        Ok(())
    }

    #[test]
    fn f8c_f13d_f13a_joined_lines_any_position_compact_legend_and_finish_forwarding()
    -> Result<(), String> {
        // 1. F8c: joined whole-word lines (A2YWWL, %%U-34A04B, XXXYW, AJ) pass not_printed
        //    even when individual sub-parts are not standalone words on the page.
        let joined_page = "=== page 12 ===\nPackage Marking\nA2YWWL\n%%U-34A04B\nXXXYW\nAJ\n";
        let lines = vec![
            Line {
                parts: vec![
                    Part {
                        text: "A2".into(),
                        kind: "text".into(),
                        name: String::new(),
                    },
                    Part {
                        text: "YWW".into(),
                        kind: "placeholder".into(),
                        name: "date".into(),
                    },
                    Part {
                        text: "L".into(),
                        kind: "placeholder".into(),
                        name: "lot".into(),
                    },
                ],
                separator: None,
            },
            Line {
                parts: vec![
                    Part {
                        text: "%%U".into(),
                        kind: "placeholder".into(),
                        name: "lot".into(),
                    },
                    Part {
                        text: "34A04B".into(),
                        kind: "text".into(),
                        name: String::new(),
                    },
                ],
                separator: Some("-".into()),
            },
            Line {
                parts: vec![
                    Part {
                        text: "XXX".into(),
                        kind: "text".into(),
                        name: String::new(),
                    },
                    Part {
                        text: "YW".into(),
                        kind: "placeholder".into(),
                        name: "date".into(),
                    },
                ],
                separator: Some("".into()),
            },
            Line {
                parts: vec![
                    Part {
                        text: "A".into(),
                        kind: "placeholder".into(),
                        name: "date".into(),
                    },
                    Part {
                        text: "J".into(),
                        kind: "text".into(),
                        name: String::new(),
                    },
                ],
                separator: None,
            },
        ];
        assert!(
            not_printed(joined_page, &lines).is_empty(),
            "whole-word joined lines must pass not_printed: {:?}",
            not_printed(joined_page, &lines)
        );
        // Negative control: fabricated joined token ZZ9Q must still fail!
        let bad_lines = vec![Line {
            parts: vec![
                Part {
                    text: "ZZ".into(),
                    kind: "text".into(),
                    name: String::new(),
                },
                Part {
                    text: "9Q".into(),
                    kind: "text".into(),
                    name: String::new(),
                },
            ],
            separator: None,
        }];
        assert_eq!(
            not_printed(joined_page, &bad_lines),
            vec!["\"ZZ\"", "\"9Q\""],
            "unprinted split token ZZ9Q must remain refused"
        );

        // 2. F13d: legend_diagram_is_compact works with fixed text at any position (e.g. [placeholder("A"), text("J")]).
        let diagram_p = "=== page 1 ===\nMARKING DIAGRAM\nA = Date code\nJ = Device code\nA J\n";
        let line_aj = Line {
            parts: vec![
                Part {
                    text: "A".into(),
                    kind: "placeholder".into(),
                    name: "date".into(),
                },
                Part {
                    text: "J".into(),
                    kind: "text".into(),
                    name: String::new(),
                },
            ],
            separator: None,
        };
        assert!(
            legend_diagram_is_compact(diagram_p, &line_aj),
            "[placeholder(A), text(J)] on compact legend diagram must detect compact separator"
        );
        assert_eq!(
            detect_line_separators(diagram_p, core::slice::from_ref(&line_aj)),
            vec![vec![String::new()]]
        );

        // 3. F13a: finish ("printed_label") is validated and forwarded in library.set_marking,
        //    invalid finish is refused, and omitted finish is omitted from JSON.
        let mut st = crate::tests::started("Omron G6K-2F-Y-DC5")?;
        st.root_id = 1;
        st.component_draft = 42;
        st.revision = 7;
        st.marking.attempts = 3;
        st.marking.attempt = 1;
        st.marking.document = "g6k.pdf".into();
        st.marking.page = 5;
        st.marking.text = "blob:p5".into();
        st.open.clear();

        // Invalid finish refused before mark-cite.
        let reqs_bad = modelled(
            &mut st,
            "mark-lines",
            &[
                r#"{"lines":[{"parts":[{"kind":"text","text":"G6K"}]}],"finish":"sparkle_paint"}"#
                    .into(),
            ],
            String::new(),
        );
        assert!(
            reqs_bad
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "marking")),
            "unknown finish must be refused: {reqs_bad:?}"
        );
        assert!(st.marking.note.contains("printed_label"));

        // Valid finish "printed_label" forwarded to library.set_marking.
        let _ = modelled(
            &mut st,
            "mark-lines",
            &[
                r#"{"lines":[{"parts":[{"kind":"text","text":"G6K"}]}],"finish":"printed_label"}"#
                    .into(),
            ],
            String::new(),
        );
        assert_eq!(st.marking.finish.as_deref(), Some("printed_label"));
        let reqs_ok = replied(
            &mut st,
            "mark-cite",
            0,
            String::new(),
            r#"{"/text":"=== page 5 ===\nMarking: G6K printed adhesive label\n"}"#,
            None,
        );
        assert!(
            reqs_ok.iter().any(|r| matches!(
                r,
                Request::Call { entry, params, .. }
                    if entry == "library.set_marking" && params.contains(r#""finish":"printed_label""#)
            )),
            "mark-set must forward finish to library.set_marking: {reqs_ok:?}"
        );
        Ok(())
    }
}
