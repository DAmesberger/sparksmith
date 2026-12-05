//! KiCad import: a dropped KiCad project as real parts and a board
//! (`docs/design/decision-engine.md`, "KiCad import").
//!
//! 1. **Inventory.** `kicad.read` reads the project once; its distinct
//!    parts (by footprint, value, part number and symbol) are what the
//!    rest decides.
//! 2. **Already made?** A part with a part number is looked up in the
//!    libraries (`library.search`). A hit is recorded; the build cannot
//!    place a library part yet, so it is still made from the file and the
//!    parts item says so.
//! 3. **A generator per part.** `library.match_generators` with the part's
//!    lands: one preset chosen is taken (chip passives become one group
//!    row); several that fit are offered with the first recommended; none
//!    that fits, for a part with a part number, asks the model for the
//!    package's code from the part number alone. The code is a guess until
//!    the engine bears it out: a preset of that code must fit the lands,
//!    and after the build the copper must compare identical. A code no
//!    preset of which fits the lands goes to the parts item, never settled.
//!    A part without either is open: it is made from the file's lands and
//!    needs a datasheet (child runs of part design come later).
//! 4. **At most three items before the build:** the parts, the datasheets
//!    the open parts need, and what the read did not understand.
//! 5. **The build**, each part made as decided; then each generated part's
//!    copper against the file (`kicad.compare_copper`), and what the build
//!    found, listed after it.
//!
//! The model's requests hold part numbers only: never the board, the
//! schematic, a net or a reference. The module is one pure function
//! ([`step`]); the tables stay with the host, named by handle.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::export_plugin;
use sparksmith_generator_sdk::step::Plugin;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Answer, Candidate, Confidence, Decision, Event, Evidence, Outcome, PLACE_CHAT, Request, Source,
    Status, Usage, Verified, Waits, limits,
};

/// The state format this module writes.
pub const STATE_VERSION: u32 = 2;

/// The decision kinds, as the manifest declares them.
pub const KIND_KNOWN: &str = "part.known";
pub const KIND_MAKE: &str = "part.make";
pub const KIND_CODE: &str = "package.code";
pub const KIND_COPPER: &str = "part.copper";
pub const KIND_FINDINGS: &str = "findings";

/// The item layouts (`data/items/<name>.json`).
const PARTS: &str = "parts";
const DATASHEETS: &str = "datasheets";
const FINDINGS: &str = "findings";
const BUILT: &str = "built";

/// Most parts the plugin decides one by one; more are built as the import
/// decides, and the result says how many (the state holds what is open,
/// [`limits::STATE_BYTES`]).
pub const MAX_PARTS: usize = 96;
/// Most fitting presets kept for a part several fit.
const MAX_FITS: usize = 4;
/// Most findings kept from the read.
const MAX_FINDINGS: usize = 16;
/// Most documents read for the open parts' numbers.
const MAX_SHEETS: usize = 32;
/// The longest text kept of a value, part number or code.
const MAX_TEXT: usize = 64;
/// The longest note kept of a child run's end.
const MAX_NOTE: usize = 160;
/// Search rows looked at for a part number, and the pointers that read each
/// row's part number and pinned component by its index (a list of an
/// optional field would leave the rows without one out and misalign).
const HITS: usize = 3;
const HIT_POINTERS: [&str; 18] = [
    "/result/results/0/entry/mpn",
    "/result/results/1/entry/mpn",
    "/result/results/2/entry/mpn",
    "/result/results/0/entry/implements",
    "/result/results/1/entry/implements",
    "/result/results/2/entry/implements",
    "/result/results/0/entry/source/library",
    "/result/results/1/entry/source/library",
    "/result/results/2/entry/source/library",
    "/result/results/0/entry/source/online",
    "/result/results/1/entry/source/online",
    "/result/results/2/entry/source/online",
    "/result/results/0/entry/source_lineage",
    "/result/results/1/entry/source_lineage",
    "/result/results/2/entry/source_lineage",
    "/result/results/0/entry/revision",
    "/result/results/1/entry/revision",
    "/result/results/2/entry/revision",
];
/// Designator prefixes of chip passives: one group row.
const PASSIVES: &[&str] = &["R", "C", "L", "FB"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Inputs {
    project: Project,
    /// The PDFs given, and those in the project's folder, as the host gives
    /// a `files` input.
    #[serde(default)]
    datasheets: Vec<Sheet>,
}

/// One attached document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Sheet {
    pub title: String,
    pub pages: u32,
}

/// The dropped project, as the host gives a `project` input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Project {
    title: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Policies {
    #[serde(default)]
    decisions: BTreeMap<String, Policy>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Policy {
    #[serde(default)]
    attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Starting the new project the import fills: it never replaces the
    /// open one.
    Starting,
    Reading,
    Deciding,
    /// Reading the first pages of the documents given, for part numbers.
    Matching,
    /// Making the parts that have a datasheet, as child runs.
    Children,
    Showing,
    Building,
    Rereading,
    Comparing,
    Done,
    Cancelled,
    Failed,
}

/// How one part stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// Not looked at yet.
    Pending,
    /// One preset chosen by the lands.
    Generator,
    /// Several presets fit; the first is recommended.
    Several,
    /// The model named the code, a preset of it fits the lands; verified
    /// only by the copper after the build.
    Named,
    /// The model named a code no preset of which fits the lands.
    Disagrees,
    /// No generator: made from the file's lands, needs a datasheet.
    Open,
    /// A part of the open project's library carries its part number: placed
    /// as that part, its copper compared after the build.
    Library,
}

/// One distinct part of the read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub index: u32,
    pub prefix: String,
    pub value: String,
    pub mpn: String,
    /// Its footprints, and the first one's reference.
    pub uses: u32,
    pub first: String,
    pub standing: Standing,
    /// The library part that carries the part number, when one does, and
    /// the component revision it pins (0 when none).
    pub known: String,
    pub library_id: u64,
    pub library_revision: u64,
    /// A folder's or the online library's Part that carries the part
    /// number, while it is brought into the project: its library, its own
    /// lineage and revision.
    pub found_in: String,
    pub found_lineage: String,
    pub found_revision: u64,
    /// Why such a Part could not be brought in, when it could not.
    pub fetch_note: String,
    /// The preset it is made with (`generator/preset`).
    pub preset: String,
    pub fits: Vec<String>,
    /// The code the model named.
    pub code: String,
    /// After the build: `identical`, `differs` or empty.
    pub copper: String,
    /// The file its `Datasheet` field names inside the project folder (its
    /// name), and whether the field is a web link, which is listed for
    /// the person and never fetched.
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub link: bool,
    /// The document that prints its part number on its first pages, and
    /// the page; empty while none does.
    #[serde(default)]
    pub sheet: String,
    #[serde(default)]
    pub sheet_page: u32,
    /// The manufacturer the file names.
    #[serde(default)]
    pub manufacturer: String,
    /// Its child run of part design: empty before, `making`, `made` (and
    /// published) or `not made`, with what it ended with.
    #[serde(default)]
    pub child: String,
    #[serde(default)]
    pub child_note: String,
}

/// A request the plugin waits on: what it is, for which part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub id: u32,
    pub what: String,
    pub part: u32,
}

/// What the read did not understand, or the build reported.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub code: String,
    pub title: String,
    pub count: u64,
    /// Which finding this is: a hash of its code, its subject (the part it
    /// names, or none) and its whole text, before the title was clipped.
    /// Two rows are one finding only when it matches.
    pub id: String,
}

/// What the plugin remembers: what is open and the small facts of each
/// part. No lands, no nets, no references beyond each part's first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct State {
    pub v: u32,
    pub phase: Phase,
    pub title: String,
    /// The `kicad.read` handle, and the handle of its whole reply (which
    /// holds the lands the matching names by pointer).
    pub source: String,
    pub tables: String,
    pub parts: Vec<Part>,
    /// Parts past [`MAX_PARTS`], built as the import decides.
    pub more: u32,
    pub findings: Vec<Finding>,
    pub attempts_code: u32,
    pub attempt: u32,
    pub next_id: u32,
    pub open: Vec<Open>,
    /// Items shown before the build.
    pub items: u32,
    /// The built parts' footprints, by part index: `(index, id, revision)`.
    pub built: Vec<(u32, u64, u64)>,
    pub after: Vec<Finding>,
    /// What the build could not import (the report's refused rows),
    /// counted whole: any makes the import partial.
    #[serde(default)]
    pub refused: u64,
    pub summary: String,
    /// The documents the run was given, and whether their first pages were
    /// read for the open parts' numbers.
    #[serde(default)]
    pub sheets: Vec<Sheet>,
    #[serde(default)]
    pub matched: bool,
    /// Whether the children were started, and the id of the item that
    /// shows them as they end (0 before).
    #[serde(default)]
    pub children: bool,
    #[serde(default)]
    pub progress: u32,
}

/// A reply, an answer or a child's result the plugin reads, decoded; or
/// the step refused with the codec's words. A reply that does not read
/// is never taken as an empty one: an empty preview would read as "no
/// findings" and pass a check it did not make.
pub(crate) fn decoded<T: sparksmith_generator_sdk::step::serde::de::DeserializeOwned>(
    text: &str,
    what: &str,
) -> Result<T, String> {
    codec::read(
        text.as_bytes(),
        sparksmith_generator_sdk::step::wire::limits::EVENT_BYTES,
    )
    .map_err(|e| {
        format!(
            "{what} does not read as {}: {e}",
            core::any::type_name::<T>()
                .rsplit("::")
                .next()
                .unwrap_or("its shape")
        )
    })
}

fn json<T: Serialize>(value: &T) -> String {
    codec::encode(value)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn clip(text: &str) -> String {
    clip_to(text, MAX_TEXT)
}

/// `text` trimmed to at most `max` bytes, on a character boundary.
fn clip_to(text: &str, max: usize) -> String {
    let text = text.trim();
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn open(state: &mut State, what: &str, part: u32) -> Open {
    let entry = Open {
        id: state.next_id,
        what: what.to_string(),
        part,
    };
    state.next_id += 1;
    state.open.push(entry.clone());
    entry
}

/// A value the host holds, named by its handle and a pointer into it.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Held<'a> {
    #[serde(rename = "$ref")]
    handle: &'a str,
    at: String,
}

fn part(state: &State, index: u32) -> Option<&Part> {
    state.parts.iter().find(|p| p.index == index)
}

/// The request an open entry stands for, from the state alone.
fn request_for(state: &State, entry: &Open) -> Request {
    let call = |name: &str, params: String, want: &[&str]| Request::Call {
        id: entry.id,
        entry: name.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    let this = part(state, entry.part);
    match entry.what.as_str() {
        "child" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Given<'a> {
                datasheets: Vec<&'a str>,
                part: String,
            }
            let (part, sheet) = this.map_or((String::new(), ""), |p| {
                (
                    format!("{} {}", p.manufacturer, p.mpn).trim().to_string(),
                    p.sheet.as_str(),
                )
            });
            Request::Sub {
                id: entry.id,
                plugin: PART_DESIGN.into(),
                inputs: json(&Given {
                    datasheets: vec![sheet],
                    part,
                }),
            }
        }
        "sheet" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Text<'a> {
                document: &'a str,
                pages: &'a str,
            }
            let sheet = state.sheets.get(entry.part as usize);
            let document = sheet.map_or("", |s| s.title.as_str());
            // Its first two pages, or its one.
            let pages = if sheet.is_some_and(|s| s.pages >= 2) {
                SHEET_PAGES
            } else {
                "1"
            };
            call(
                "assist.document_text",
                json(&Text { document, pages }),
                &["/text"],
            )
        }
        "new" => call("project.new", "{}".into(), &["/revision"]),
        "read" | "reread" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Read<'a> {
                source: &'a str,
            }
            call(
                "kicad.read",
                json(&Read {
                    source: &state.title,
                }),
                if entry.what == "read" {
                    &[
                        "/handle",
                        "/parts/*/index",
                        "/parts/*/prefix",
                        "/parts/*/value",
                        "/parts/*/part_number",
                        "/parts/*/uses",
                        "/parts/*/manufacturer",
                        "/parts/*/datasheet_url",
                        "/parts/*/datasheet_file",
                        "/not_understood/*/code",
                        "/not_understood/*/title",
                        "/not_understood/*/count",
                    ]
                } else {
                    &["/handle"]
                },
            )
        }
        "lookup" | "relookup" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Search {
                query: String,
                limit: u32,
            }
            // Every library the person has (the project's, the folders, the
            // online library), as the part plugin's step 0 searches; after a
            // folder's part is brought in, the project's own Parts.
            let mpn = this.map(|p| p.mpn.as_str()).unwrap_or_default();
            call(
                "library.search",
                json(&Search {
                    query: if entry.what == "relookup" {
                        format!("src:project kind:part {mpn}")
                    } else {
                        mpn.to_string()
                    },
                    limit: HITS as u32,
                }),
                &HIT_POINTERS,
            )
        }
        "fetch" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Fetch<'a> {
                library: &'a str,
                lineage: &'a str,
                revision: u64,
            }
            let p = this;
            call(
                "library.import_from_folder",
                json(&Fetch {
                    library: p.map(|p| p.found_in.as_str()).unwrap_or_default(),
                    lineage: p.map(|p| p.found_lineage.as_str()).unwrap_or_default(),
                    revision: p.map_or(0, |p| p.found_revision),
                }),
                &[],
            )
        }
        "match" | "recheck" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Known<'a> {
                lands: Held<'a>,
                prefix: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                package: Option<&'a str>,
                #[serde(skip_serializing_if = "Option::is_none")]
                part_number: Option<&'a str>,
            }
            let p = this;
            call(
                "library.match_generators",
                json(&Known {
                    lands: Held {
                        handle: &state.tables,
                        at: format!("/parts/{}/lands", entry.part),
                    },
                    prefix: p.map(|p| p.prefix.as_str()).unwrap_or_default(),
                    package: p
                        .filter(|_| entry.what == "recheck")
                        .map(|p| p.code.as_str()),
                    part_number: p.map(|p| p.mpn.as_str()).filter(|m| !m.is_empty()),
                }),
                &["/chosen", "/presets/*/fits", "/presets/*/name"],
            )
        }
        "code" => {
            // The part number and nothing else of the design.
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Values<'a> {
                attempt: String,
                part_number: &'a str,
            }
            Request::Model {
                id: entry.id,
                prompt: "package".into(),
                values: json(&Values {
                    attempt: state.attempt.to_string(),
                    part_number: this.map(|p| p.mpn.as_str()).unwrap_or_default(),
                }),
                context: Vec::new(),
                schema: "package".into(),
                tools: Vec::new(),
                samples: 1,
            }
        }
        "parts" => Request::Item {
            id: entry.id,
            layout: PARTS.into(),
            data: parts_data(state),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "datasheets" => Request::Item {
            id: entry.id,
            layout: DATASHEETS.into(),
            data: datasheets_data(state),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "findings" => Request::Item {
            id: entry.id,
            layout: FINDINGS.into(),
            data: findings_data("What the read did not understand", &state.findings),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        "build" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            #[serde(rename_all = "snake_case")]
            enum Make<'a> {
                SourceLands,
                Preset(&'a str),
                Library { id: u64, revision: u64 },
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Choice<'a> {
                part: u32,
                make: Make<'a>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Build<'a> {
                source: &'a str,
                parts: Vec<Choice<'a>>,
            }
            let parts = state
                .parts
                .iter()
                .filter_map(|p| {
                    let make = match p.standing {
                        Standing::Generator | Standing::Several | Standing::Named => {
                            Make::Preset(p.preset.as_str())
                        }
                        Standing::Disagrees | Standing::Open => Make::SourceLands,
                        Standing::Library => Make::Library {
                            id: p.library_id,
                            revision: p.library_revision,
                        },
                        Standing::Pending => return None,
                    };
                    Some(Choice {
                        part: p.index,
                        make,
                    })
                })
                .collect();
            call(
                "kicad.build",
                json(&Build {
                    source: &state.source,
                    parts,
                }),
                &[
                    "/parts/*/part",
                    "/parts/*/footprint",
                    "/parts/*/library",
                    "/parts/*/refused",
                    "/report/*/code",
                    "/report/*/title",
                    "/report/*/count",
                    "/report/*/refused",
                    "/summary",
                ],
            )
        }
        "compare" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Footprint {
                id: u64,
                revision: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Compare<'a> {
                part: Footprint,
                source: &'a str,
                source_part: u32,
            }
            let (id, revision) = state
                .built
                .iter()
                .find(|(i, _, _)| *i == entry.part)
                .map(|(_, id, rev)| (*id, *rev))
                .unwrap_or_default();
            call(
                "kicad.compare_copper",
                json(&Compare {
                    part: Footprint { id, revision },
                    source: &state.source,
                    source_part: entry.part,
                }),
                &["/identical", "/differences"],
            )
        }
        _ => Request::Item {
            id: entry.id,
            layout: BUILT.into(),
            data: findings_data("What the build found", &state.after),
            waits: Waits::No,
            place: PLACE_CHAT.into(),
        },
    }
}

fn passive(p: &Part) -> bool {
    PASSIVES.contains(&p.prefix.as_str()) && p.standing == Standing::Generator
}

fn generator_title(preset: &str) -> &str {
    preset.split('/').next_back().unwrap_or(preset)
}

/// The parts item's data: counts, the passives as group rows, every other
/// part as a row.
fn parts_data(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row {
        part: String,
        number: String,
        footprints: u32,
        generator: String,
        state: String,
        note: String,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Data {
        title: String,
        summary: String,
        rows: Vec<Row>,
    }
    let footprints: u32 = state.parts.iter().map(|p| p.uses).sum();
    let count = |s: Standing| state.parts.iter().filter(|p| p.standing == s).count();
    let mut groups: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    for p in state.parts.iter().filter(|p| passive(p)) {
        let g = groups.entry(p.prefix.as_str()).or_default();
        g.0 += 1;
        g.1 += p.uses;
    }
    let mut rows: Vec<Row> = groups
        .iter()
        .map(|(prefix, (parts, uses))| Row {
            part: format!("{prefix} chip passives"),
            number: String::new(),
            footprints: *uses,
            generator: "chip, by lands and value".into(),
            state: "ok".into(),
            note: format!("{parts} parts for {uses} footprints"),
        })
        .collect();
    for p in state.parts.iter().filter(|p| !passive(p)) {
        let (state_word, note) = match p.standing {
            Standing::Generator => ("ok", String::new()),
            Standing::Several => (
                "check",
                format!(
                    "{} presets fit; {} recommended",
                    p.fits.len(),
                    generator_title(&p.preset)
                ),
            ),
            Standing::Named => (
                "check",
                format!(
                    "package {} from its part number; held to the copper after the build",
                    p.code
                ),
            ),
            Standing::Disagrees => (
                "open",
                format!(
                    "package {} from its part number, but no preset of it fits the lands",
                    p.code
                ),
            ),
            Standing::Open | Standing::Pending => ("open", "needs a datasheet and a body".into()),
            Standing::Library => (
                "ok",
                format!(
                    "placed from your library as {}; its copper is compared after the build",
                    p.known
                ),
            ),
        };
        let note = if p.known.is_empty() || p.standing == Standing::Library {
            note
        } else {
            format!(
                "{} is in a library but could not be brought in ({}); {note}",
                p.known,
                if p.fetch_note.is_empty() {
                    "no revision to copy"
                } else {
                    p.fetch_note.as_str()
                }
            )
        };
        rows.push(Row {
            part: format!("{} {}", p.first, p.value),
            number: p.mpn.clone(),
            footprints: p.uses,
            generator: if p.preset.is_empty() {
                "—".into()
            } else {
                generator_title(&p.preset).to_string()
            },
            state: state_word.into(),
            note,
        });
    }
    let summary = format!(
        "{} distinct parts for {footprints} footprints: {} from your library, {} by a generator, {} with a choice, {} named from a part number, {} open{}",
        state.parts.len(),
        count(Standing::Library),
        count(Standing::Generator),
        count(Standing::Several),
        count(Standing::Named),
        count(Standing::Open) + count(Standing::Disagrees),
        if state.more > 0 {
            format!("; {} more built as the import decides", state.more)
        } else {
            String::new()
        }
    );
    json(&Data {
        title: format!("Parts ─ {} distinct parts", state.parts.len()),
        summary,
        rows,
    })
}

fn needs_datasheet(p: &Part) -> bool {
    matches!(p.standing, Standing::Open | Standing::Disagrees) && !p.mpn.is_empty()
}

fn datasheets_data(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row<'a> {
        part: String,
        number: String,
        /// The document that prints its number, with the page.
        sheet: String,
        /// Its `Datasheet` link, from the read's tables by handle: for the
        /// person to open and attach. The app never fetches it.
        link: Option<Held<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Data<'a> {
        title: String,
        summary: String,
        rows: Vec<Row<'a>>,
    }
    let rows: Vec<Row<'_>> = state
        .parts
        .iter()
        .filter(|p| needs_datasheet(p))
        .map(|p| Row {
            part: format!("{} {}", p.first, p.value),
            number: p.mpn.clone(),
            sheet: if p.sheet.is_empty() {
                String::new()
            } else {
                format!("{}, page {}", p.sheet, p.sheet_page)
            },
            link: p.link.then(|| Held {
                handle: &state.tables,
                at: format!("/parts/{}/datasheet_url", p.index),
            }),
        })
        .collect();
    let matched = rows.iter().filter(|r| !r.sheet.is_empty()).count();
    json(&Data {
        title: format!("Datasheets ─ {} parts", rows.len()),
        summary: format!(
            "These parts have no generator. {matched} of them have a datasheet that prints their part number. The others are built from the file's lands, typed but unverified, and publishing them waits for a datasheet: a link from the file is listed for you to open and attach; the app does not fetch it."
        ),
        rows,
    })
}

/// Add a finding to `list`, a findings table keyed by its shown title. A
/// finding is one by its code, its subject (the part it names, or none) and
/// its whole `text`: met again, its count grows. Another finding whose title
/// clipped to `max` bytes reads as one already listed is told apart by a
/// number, so no two rows share a title. At most [`MAX_FINDINGS`].
fn add_finding(
    list: &mut Vec<Finding>,
    code: &str,
    subject: &str,
    text: &str,
    count: u64,
    max: usize,
) {
    let id = finding_id(code, subject, text);
    if let Some(known) = list.iter_mut().find(|f| f.id == id) {
        known.count = known.count.saturating_add(count);
        return;
    }
    if list.len() >= MAX_FINDINGS {
        return;
    }
    let mut title = clip_to(text, max);
    let mut n = 2;
    while list.iter().any(|f| f.title == title) {
        let mark = format!(" ({n})");
        title = format!("{}{mark}", clip_to(text, max.saturating_sub(mark.len())));
        n += 1;
    }
    list.push(Finding {
        code: clip(code),
        title,
        count,
        id,
    });
}

/// A finding's identity: FNV-1a over its code, subject and whole text, as
/// hex. Not a security hash: it only tells findings apart within one run.
fn finding_id(code: &str, subject: &str, text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [code, subject, text] {
        for byte in part.bytes().chain(core::iter::once(0x1f)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

fn findings_data(title: &str, findings: &[Finding]) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Data<'a> {
        title: String,
        summary: &'a str,
        rows: &'a [Finding],
    }
    json(&Data {
        title: format!("{title} ─ {}", findings.len()),
        summary: "Listed, never corrected: the schematic wins, and Issues keeps each.",
        rows: findings,
    })
}

fn answer(
    value: &str,
    by: &str,
    why: String,
    verified: Vec<Verified>,
    confidence: Confidence,
) -> Answer {
    Answer {
        value: value.into(),
        by: by.into(),
        why,
        verified,
        confidence,
        usage: Usage::default(),
        revision: 0,
    }
}

fn verified(by: &str, ok: bool, note: &str) -> Verified {
    Verified {
        by: by.into(),
        ok,
        note: note.into(),
    }
}

fn decision(id: String, kind: &str, question: String, answer: Answer, status: Status) -> Decision {
    Decision {
        id,
        kind: kind.into(),
        question,
        candidates: Vec::new(),
        answer: Some(answer),
        status,
    }
}

/// A part's make decision as it stands.
fn make_decision(p: &Part) -> Decision {
    let question = format!("How is {} {} made?", p.first, p.value);
    let id = format!("part/{}/make", p.index);
    let (value, by, why, status, confidence) = match p.standing {
        Standing::Generator => (
            p.preset.clone(),
            "check:library.match_generators",
            "The one preset its lands identify.".to_string(),
            Status::Unverified,
            Confidence::High,
        ),
        Standing::Several => (
            p.preset.clone(),
            "check:library.match_generators",
            format!(
                "{} presets fit its lands; the first is taken.",
                p.fits.len()
            ),
            Status::Unverified,
            Confidence::Medium,
        ),
        Standing::Named => (
            p.preset.clone(),
            "model",
            format!(
                "The model named package {} from the part number; a preset of it fits the lands.",
                p.code
            ),
            Status::Unverified,
            Confidence::Low,
        ),
        Standing::Disagrees => (
            "source".to_string(),
            "model",
            format!(
                "The model named package {}, but no preset of it fits the lands: the file's lands, for the person.",
                p.code
            ),
            Status::Unverified,
            Confidence::Low,
        ),
        Standing::Library => (
            format!("library {} {}", p.library_id, p.library_revision),
            "rule:library-search",
            format!(
                "The project's library has {}: it is placed as that part, not made again.",
                p.known
            ),
            Status::Unverified,
            Confidence::High,
        ),
        Standing::Open | Standing::Pending => (
            "source".to_string(),
            "rule:no-generator",
            "No generator makes it: the file's lands, until a datasheet is read.".to_string(),
            Status::Unverified,
            Confidence::Low,
        ),
    };
    let mut checked = Vec::new();
    match p.copper.as_str() {
        "identical" => checked.push(verified("copper-identical", true, "")),
        "differs" => checked.push(verified(
            "copper-identical",
            false,
            "the built footprint's copper differs from the file's",
        )),
        _ => {}
    }
    let status = match (status, p.copper.as_str()) {
        (Status::Unverified | Status::Settled, "identical") => Status::Settled,
        (_, "differs") => Status::Unverified,
        (status, _) => status,
    };
    decision(
        id,
        KIND_MAKE,
        question,
        answer(&value, by, why, checked, confidence),
        status,
    )
}

fn ask(state: &mut State, what: &str, part: u32, phase: Phase) -> Vec<Request> {
    state.phase = phase;
    let entry = open(state, what, part);
    vec![request_for(state, &entry)]
}

/// The next part to look at, from `after` on, and the first request for it;
/// none left: the items.
fn next_part(state: &mut State, from: usize) -> Vec<Request> {
    let Some(p) = state.parts.get(from).cloned() else {
        return sheets_or_items(state);
    };
    state.attempt = 1;
    if p.mpn.is_empty() {
        ask(state, "match", p.index, Phase::Deciding)
    } else {
        ask(state, "lookup", p.index, Phase::Deciding)
    }
}

fn position(state: &State, index: u32) -> usize {
    state
        .parts
        .iter()
        .position(|p| p.index == index)
        .unwrap_or(state.parts.len())
}

/// The pages of a document read for part numbers: its first ones, where a
/// datasheet names the parts it covers.
const SHEET_PAGES: &str = "1-2";
/// The decision kind of a part's datasheet, as the manifest declares it.
pub const KIND_DATASHEET: &str = "part.datasheet";

/// Before the items: each document the run was given is read once, its
/// first pages, for the part numbers of the parts no generator makes.
fn sheets_or_items(state: &mut State) -> Vec<Request> {
    if state.matched || state.sheets.is_empty() || !state.parts.iter().any(needs_datasheet) {
        return items(state);
    }
    state.matched = true;
    state.phase = Phase::Matching;
    let mut requests = Vec::new();
    for k in 0..state.sheets.len() {
        let entry = open(state, "sheet", k as u32);
        requests.push(request_for(state, &entry));
    }
    requests
}

/// The plugin a part with a datasheet is made by, as a child run.
pub const PART_DESIGN: &str = "part-design";
/// The decision kind of a part made from its datasheet by a child run.
pub const KIND_DESIGN: &str = "part.design";
/// The layout that shows the children as they end.
const CHILDREN: &str = "children";
/// Most parts made by children in one import.
const MAX_CHILDREN: usize = 16;

/// The parts no generator makes and that have a datasheet: each is made by
/// part design from it, as a child run, all in one group; an item shows
/// them as they end. None: the items.
fn children_or_items(state: &mut State) -> Vec<Request> {
    if state.children {
        return items(state);
    }
    state.children = true;
    let made: Vec<u32> = state
        .parts
        .iter()
        .filter(|p| needs_datasheet(p) && !p.sheet.is_empty())
        .map(|p| p.index)
        .take(MAX_CHILDREN)
        .collect();
    if made.is_empty() {
        return items(state);
    }
    state.phase = Phase::Children;
    for p in state.parts.iter_mut().filter(|p| made.contains(&p.index)) {
        p.child = "making".into();
    }
    state.progress = state.next_id;
    state.next_id += 1;
    let mut requests = vec![progress(state)];
    for index in made {
        let entry = open(state, "child", index);
        requests.push(request_for(state, &entry));
    }
    requests
}

/// The item that shows the children: each part, its datasheet, and how its
/// run stands. Sent again, under the same id, as each ends.
fn progress(state: &State) -> Request {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row<'a> {
        part: String,
        number: &'a str,
        sheet: &'a str,
        state: &'a str,
        note: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Data<'a> {
        title: String,
        summary: String,
        rows: Vec<Row<'a>>,
    }
    let rows: Vec<Row<'_>> = state
        .parts
        .iter()
        .filter(|p| !p.child.is_empty())
        .map(|p| Row {
            part: format!("{} {}", p.first, p.value),
            number: &p.mpn,
            sheet: &p.sheet,
            state: &p.child,
            note: &p.child_note,
        })
        .collect();
    let running = rows.iter().filter(|r| r.state == "making").count();
    Request::Item {
        id: state.progress,
        layout: CHILDREN.into(),
        data: json(&Data {
            title: format!("Parts from their datasheets ─ {}", rows.len()),
            summary: if running > 0 {
                format!("Part design makes each from its datasheet; {running} still running.")
            } else {
                "Part design has made what it could; the build places each made part.".into()
            },
            rows,
        }),
        waits: Waits::No,
        place: PLACE_CHAT.into(),
    }
}

/// A child run ended for the part `index`: a part made and published is
/// placed as that part; otherwise the part stays open, saying why. The
/// child's ledger is cited by its handle.
fn child_ended(
    state: &mut State,
    index: u32,
    outcome: Outcome,
    result: &str,
    ledger: &str,
) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Made {
        #[serde(default)]
        component: u64,
        #[serde(default)]
        revision: u64,
        #[serde(default)]
        mpn: String,
        #[serde(default)]
        published: bool,
        #[serde(default)]
        error: String,
    }
    // A result that does not read is this part's failure, with the
    // codec's words: not "ended without publishing".
    let made: Made = match crate::decoded(result, "the child run's result") {
        Ok(made) => made,
        Err(why) => Made {
            error: why,
            ..Made::default()
        },
    };
    let at = position(state, index);
    let Some(p) = state.parts.get_mut(at) else {
        return Vec::new();
    };
    let placed =
        outcome == Outcome::Made && made.published && made.component > 0 && made.revision > 0;
    if placed {
        p.standing = Standing::Library;
        p.library_id = made.component;
        p.library_revision = made.revision;
        p.known = clip(if made.mpn.is_empty() {
            &p.mpn
        } else {
            &made.mpn
        });
        p.child = "made".into();
        p.child_note = clip_to(&format!("made from {} and published", p.sheet), MAX_NOTE);
    } else {
        p.child = "not made".into();
        p.child_note = clip_to(
            &if !made.error.is_empty() {
                made.error.clone()
            } else if outcome == Outcome::Made || outcome == Outcome::Partial {
                "part design ended without publishing it".into()
            } else {
                "part design could not make it".into()
            },
            MAX_NOTE,
        );
    }
    let evidence = Evidence {
        source: Source::Object,
        reference: ledger.into(),
        page: 0,
        location: "the child run's ledger".into(),
        quote: p.child_note.clone(),
    };
    let decision = Decision {
        id: format!("part/{}/design", p.index),
        kind: KIND_DESIGN.into(),
        question: format!("Is {} made from its datasheet?", p.mpn),
        candidates: vec![Candidate {
            value: p.child.clone(),
            title: p.child_note.clone(),
            evidence: vec![evidence],
        }],
        answer: Some(Answer {
            value: p.child.clone(),
            by: format!("check:{PART_DESIGN}"),
            why: p.child_note.clone(),
            verified: Vec::new(),
            confidence: Confidence::High,
            usage: Usage::default(),
            revision: 0,
        }),
        status: if placed {
            Status::Settled
        } else {
            Status::Unverified
        },
    };
    let mut requests = vec![Request::Record {
        decisions: vec![decision],
    }];
    requests.push(progress(state));
    if !state.open.iter().any(|o| o.what == "child") {
        requests.extend(items(state));
    }
    requests
}

/// A word as a page or a part number has it, for comparing: no
/// punctuation at its ends, any case.
fn word(token: &str) -> String {
    token
        .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '.'))
        .to_lowercase()
}

/// The first page of `text` (as the document-text entry marks its pages,
/// `=== page N ===`) that prints `number`, its words one after another.
fn printed_page(text: &str, number: &str) -> Option<u32> {
    let number: Vec<String> = number.split_whitespace().map(word).collect();
    if number.is_empty() {
        return None;
    }
    let mut page = 0;
    let mut words: Vec<String> = Vec::new();
    let mut found = None;
    let mut close = |page: u32, words: &mut Vec<String>| {
        if found.is_none() && words.windows(number.len()).any(|w| w == number.as_slice()) {
            found = Some(page);
        }
        words.clear();
    };
    for line in text.lines() {
        if let Some(n) = line
            .trim()
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok())
        {
            close(page, &mut words);
            page = n;
            continue;
        }
        words.extend(line.split_whitespace().map(word).filter(|w| !w.is_empty()));
    }
    close(page, &mut words);
    found.filter(|page| *page > 0)
}

/// `p`'s datasheet: the document that prints its part number, by a rule.
fn datasheet_decision(p: &Part) -> Decision {
    let evidence = Evidence {
        source: Source::Document,
        reference: p.sheet.clone(),
        page: p.sheet_page,
        location: "first pages".into(),
        quote: p.mpn.clone(),
    };
    Decision {
        id: format!("part/{}/datasheet", p.index),
        kind: KIND_DATASHEET.into(),
        question: format!("Which datasheet is {}'s?", p.mpn),
        candidates: vec![Candidate {
            value: p.sheet.clone(),
            title: format!("{}, page {}", p.sheet, p.sheet_page),
            evidence: vec![evidence],
        }],
        answer: Some(Answer {
            value: p.sheet.clone(),
            by: "rule:printed-part-number".into(),
            why: format!("Page {} prints {}.", p.sheet_page, p.mpn),
            verified: vec![Verified {
                by: "printed-part-number".into(),
                ok: true,
                note: String::new(),
            }],
            confidence: Confidence::High,
            usage: Usage::default(),
            revision: 0,
        }),
        status: Status::Settled,
    }
}

/// The items before the build, in order: the parts, the datasheets the
/// open parts need, what the read did not understand. Each shown once.
fn items(state: &mut State) -> Vec<Request> {
    let wanted = [
        (PARTS, true),
        (DATASHEETS, state.parts.iter().any(needs_datasheet)),
        (FINDINGS, !state.findings.is_empty()),
    ];
    let next = wanted
        .iter()
        .skip(state.items as usize)
        .position(|(_, w)| *w)
        .map(|k| k + state.items as usize);
    match next {
        Some(k) => {
            state.items = k as u32 + 1;
            ask(state, wanted[k].0, 0, Phase::Showing)
        }
        None => {
            state.items = wanted.len() as u32;
            let mut requests = vec![Request::Record {
                decisions: state
                    .parts
                    .iter()
                    .take(limits::DECISIONS)
                    .map(make_decision)
                    .collect(),
            }];
            requests.push(Request::Checkpoint {
                label: "Import the KiCad project".into(),
            });
            requests.extend(ask(state, "build", 0, Phase::Building));
            requests
        }
    }
}

fn end(state: &mut State, phase: Phase, outcome: Outcome, summary: String) -> Vec<Request> {
    state.phase = phase;
    state.open.clear();
    let summary = clip_to(&summary, limits::NAME_BYTES);
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Shown<'a> {
        parts: usize,
        library: usize,
        generated: usize,
        identical: usize,
        open: Vec<String>,
        more: u32,
        findings: usize,
        built: &'a str,
    }
    let open: Vec<String> = state
        .parts
        .iter()
        .filter(|p| {
            matches!(p.standing, Standing::Open | Standing::Disagrees) || p.copper == "differs"
        })
        .map(|p| format!("{} {}", p.first, p.value))
        .collect();
    let result = json(&Shown {
        parts: state.parts.len(),
        library: state
            .parts
            .iter()
            .filter(|p| p.standing == Standing::Library)
            .count(),
        generated: state
            .parts
            .iter()
            .filter(|p| {
                matches!(
                    p.standing,
                    Standing::Generator | Standing::Several | Standing::Named
                )
            })
            .count(),
        identical: state
            .parts
            .iter()
            .filter(|p| p.copper == "identical")
            .count(),
        open,
        more: state.more,
        findings: state.findings.len() + state.after.len(),
        built: &state.summary,
    });
    vec![Request::Done {
        outcome,
        summary,
        result,
    }]
}

fn finished(state: &State) -> bool {
    matches!(state.phase, Phase::Done | Phase::Cancelled | Phase::Failed)
}

/// After the build: the next generated part to compare from `from` on;
/// none left: the build's findings and the end.
fn next_compare(state: &mut State, from: usize) -> Vec<Request> {
    let next = state.parts.iter().skip(from).find(|p| {
        matches!(
            p.standing,
            Standing::Generator | Standing::Several | Standing::Named | Standing::Library
        ) && state.built.iter().any(|(i, _, _)| *i == p.index)
    });
    if let Some(p) = next {
        let index = p.index;
        return ask(state, "compare", index, Phase::Comparing);
    }
    let mut requests = vec![Request::Record {
        decisions: state
            .parts
            .iter()
            .take(limits::DECISIONS)
            .map(make_decision)
            .collect(),
    }];
    let differs: Vec<(String, String, u64)> = state
        .parts
        .iter()
        .filter(|p| p.copper == "differs")
        .map(|p| {
            (
                p.first.clone(),
                format!(
                    "{} {}: the built copper differs from the file's",
                    p.first, p.value
                ),
                u64::from(p.uses),
            )
        })
        .collect();
    for (subject, text, count) in differs {
        add_finding(
            &mut state.after,
            "copper.differs",
            &subject,
            &text,
            count,
            MAX_TEXT,
        );
    }
    state.after.truncate(MAX_FINDINGS);
    if !state.after.is_empty() {
        let entry = open(state, "built", 0);
        requests.push(request_for(state, &entry));
        state.open.retain(|o| o.id != entry.id);
    }
    let open_parts = state
        .parts
        .iter()
        .filter(|p| {
            matches!(p.standing, Standing::Open | Standing::Disagrees) || p.copper == "differs"
        })
        .count();
    let mut summary = if open_parts == 0 && state.more == 0 {
        format!(
            "The project is built: {} parts, each made by a generator with the file's copper.",
            state.parts.len()
        )
    } else {
        format!(
            "The project is built; {open_parts} of {} parts are open and wait for a datasheet or a look.",
            state.parts.len()
        )
    };
    // What the file holds and the build could not import (a junction, a
    // no-connect flag, a track the engine refused) leaves it partial.
    if state.refused > 0 {
        summary.push_str(&format!(
            " {} things in the file were not imported; the report lists them.",
            state.refused
        ));
    }
    let outcome = if open_parts == 0 && state.more == 0 && state.refused == 0 {
        Outcome::Made
    } else {
        Outcome::Partial
    };
    requests.extend(end(state, Phase::Done, outcome, summary));
    requests
}

/// The whole plugin: the next state and the requests, from the state and
/// one event.
pub fn step(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
    let limit = limits::EVENT_BYTES;
    let (mut state, requests) = match (state, event) {
        (
            None,
            Event::Start {
                inputs, policies, ..
            },
        ) => {
            let inputs: Inputs = codec::read(inputs.as_bytes(), limit)
                .map_err(|e| format!("the inputs do not read: {e}"))?;
            let policies: Policies = codec::read(policies.as_bytes(), limit)
                .map_err(|e| format!("the policies do not read: {e}"))?;
            if inputs.project.title.trim().is_empty() {
                return Err("give the KiCad project".into());
            }
            let mut state = State {
                v: STATE_VERSION,
                phase: Phase::Starting,
                title: inputs.project.title.trim().to_string(),
                source: String::new(),
                tables: String::new(),
                parts: Vec::new(),
                more: 0,
                findings: Vec::new(),
                attempts_code: policies
                    .decisions
                    .get(KIND_CODE)
                    .map_or(1, |p| p.attempts.max(1)),
                attempt: 1,
                next_id: 1,
                open: Vec::new(),
                items: 0,
                built: Vec::new(),
                after: Vec::new(),
                refused: 0,
                summary: String::new(),
                sheets: inputs.datasheets.into_iter().take(MAX_SHEETS).collect(),
                matched: false,
                children: false,
                progress: 0,
            };
            // The new project first: the parts this run makes are published
            // into it, and the build fills it.
            let requests = ask(&mut state, "new", 0, Phase::Starting);
            (state, requests)
        }
        (None, _) => return Err("the run has no state: it starts with a start event".into()),
        (Some(_), Event::Start { .. }) => return Err("the run has already started".into()),
        (Some(state), _) if state.v != STATE_VERSION => {
            return Err(format!(
                "the state is of format {}; this plugin reads format {STATE_VERSION}",
                state.v
            ));
        }
        (Some(mut state), Event::Cancel) => {
            let requests = if finished(&state) {
                Vec::new()
            } else {
                end(
                    &mut state,
                    Phase::Cancelled,
                    Outcome::Cancelled,
                    "Stopped.".into(),
                )
            };
            (state, requests)
        }
        (Some(state), Event::Resume) => {
            let requests = state
                .open
                .iter()
                .map(|entry| request_for(&state, entry))
                .collect();
            (state, requests)
        }
        (
            Some(mut state),
            Event::Reply {
                id,
                handle,
                view,
                refusal,
                ..
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            let requests = match (entry.what.as_str(), refusal) {
                // A document's first pages: each open part whose number they
                // print takes it as its datasheet. One that cannot be read
                // gives none.
                ("sheet", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Text {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let text: Text = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Text::default(),
                    };
                    let title = state
                        .sheets
                        .get(entry.part as usize)
                        .map(|s| s.title.clone())
                        .unwrap_or_default();
                    let mut decisions = Vec::new();
                    for p in state.parts.iter_mut() {
                        if !needs_datasheet(p) || !p.sheet.is_empty() {
                            continue;
                        }
                        if let Some(page) = printed_page(&text.text, &p.mpn) {
                            p.sheet = title.clone();
                            p.sheet_page = page;
                            decisions.push(datasheet_decision(p));
                        }
                    }
                    let mut requests = Vec::new();
                    if !decisions.is_empty() {
                        decisions.truncate(limits::DECISIONS);
                        requests.push(Request::Record { decisions });
                    }
                    if !state.open.iter().any(|o| o.what == "sheet") {
                        requests.extend(children_or_items(&mut state));
                    }
                    requests
                }
                ("new", Some(refusal)) => {
                    let summary = format!(
                        "No new project was started, so nothing was imported: {}",
                        refusal.message
                    );
                    end(&mut state, Phase::Cancelled, Outcome::Cancelled, summary)
                }
                ("new", None) => ask(&mut state, "read", 0, Phase::Reading),
                ("read", Some(refusal)) => {
                    let summary =
                        format!("The KiCad project could not be read: {}", refusal.message);
                    end(&mut state, Phase::Failed, Outcome::Failed, summary)
                }
                ("read", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Read {
                        #[serde(rename = "/handle", default)]
                        handle: String,
                        #[serde(rename = "/parts/*/index", default)]
                        index: Vec<u32>,
                        #[serde(rename = "/parts/*/prefix", default)]
                        prefix: Vec<String>,
                        #[serde(rename = "/parts/*/value", default)]
                        value: Vec<Option<String>>,
                        #[serde(rename = "/parts/*/part_number", default)]
                        mpn: Vec<Option<String>>,
                        #[serde(rename = "/parts/*/uses", default)]
                        uses: Vec<Vec<String>>,
                        #[serde(rename = "/parts/*/manufacturer", default)]
                        maker: Vec<Option<String>>,
                        #[serde(rename = "/parts/*/datasheet_url", default)]
                        url: Vec<Option<String>>,
                        #[serde(rename = "/parts/*/datasheet_file", default)]
                        file: Vec<Option<String>>,
                        #[serde(rename = "/not_understood/*/code", default)]
                        codes: Vec<String>,
                        #[serde(rename = "/not_understood/*/title", default)]
                        titles: Vec<String>,
                        #[serde(rename = "/not_understood/*/count", default)]
                        counts: Vec<u64>,
                    }
                    let read: Read = codec::read(view.as_bytes(), limit)
                        .map_err(|e| format!("the read's tables do not read: {e}"))?;
                    state.source = read.handle;
                    state.tables = handle;
                    let total = read.index.len();
                    state.more = total.saturating_sub(MAX_PARTS) as u32;
                    state.parts = read
                        .index
                        .iter()
                        .enumerate()
                        .take(MAX_PARTS)
                        .map(|(k, index)| {
                            let uses = read.uses.get(k).cloned().unwrap_or_default();
                            Part {
                                index: *index,
                                prefix: clip(read.prefix.get(k).map_or("", String::as_str)),
                                value: clip(
                                    read.value.get(k).and_then(Option::as_deref).unwrap_or(""),
                                ),
                                mpn: clip(read.mpn.get(k).and_then(Option::as_deref).unwrap_or("")),
                                uses: uses.len() as u32,
                                first: clip(uses.first().map_or("", String::as_str)),
                                standing: Standing::Pending,
                                known: String::new(),
                                library_id: 0,
                                library_revision: 0,
                                found_in: String::new(),
                                found_lineage: String::new(),
                                found_revision: 0,
                                fetch_note: String::new(),
                                preset: String::new(),
                                fits: Vec::new(),
                                code: String::new(),
                                copper: String::new(),
                                file: read
                                    .file
                                    .get(k)
                                    .and_then(Option::as_deref)
                                    .map(|f| clip(f.rsplit('/').next().unwrap_or(f)))
                                    .unwrap_or_default(),
                                link: read.url.get(k).is_some_and(Option::is_some),
                                sheet: String::new(),
                                sheet_page: 0,
                                manufacturer: clip(
                                    read.maker.get(k).and_then(Option::as_deref).unwrap_or(""),
                                ),
                                child: String::new(),
                                child_note: String::new(),
                            }
                        })
                        .collect();
                    state.findings = Vec::new();
                    for ((code, title), count) in
                        read.codes.iter().zip(&read.titles).zip(&read.counts)
                    {
                        add_finding(&mut state.findings, code, "", title, *count, MAX_TEXT);
                    }
                    next_part(&mut state, 0)
                }
                (what @ ("lookup" | "relookup"), refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Hits {
                        #[serde(rename = "/result/results/0/entry/mpn", default)]
                        m0: Option<String>,
                        #[serde(rename = "/result/results/1/entry/mpn", default)]
                        m1: Option<String>,
                        #[serde(rename = "/result/results/2/entry/mpn", default)]
                        m2: Option<String>,
                        #[serde(rename = "/result/results/0/entry/implements", default)]
                        i0: Option<Pinned>,
                        #[serde(rename = "/result/results/1/entry/implements", default)]
                        i1: Option<Pinned>,
                        #[serde(rename = "/result/results/2/entry/implements", default)]
                        i2: Option<Pinned>,
                        #[serde(rename = "/result/results/0/entry/source/library", default)]
                        l0: Option<String>,
                        #[serde(rename = "/result/results/1/entry/source/library", default)]
                        l1: Option<String>,
                        #[serde(rename = "/result/results/2/entry/source/library", default)]
                        l2: Option<String>,
                        #[serde(rename = "/result/results/0/entry/source/online", default)]
                        o0: Option<String>,
                        #[serde(rename = "/result/results/1/entry/source/online", default)]
                        o1: Option<String>,
                        #[serde(rename = "/result/results/2/entry/source/online", default)]
                        o2: Option<String>,
                        #[serde(rename = "/result/results/0/entry/source_lineage", default)]
                        s0: Option<String>,
                        #[serde(rename = "/result/results/1/entry/source_lineage", default)]
                        s1: Option<String>,
                        #[serde(rename = "/result/results/2/entry/source_lineage", default)]
                        s2: Option<String>,
                        #[serde(rename = "/result/results/0/entry/revision", default)]
                        r0: Option<u64>,
                        #[serde(rename = "/result/results/1/entry/revision", default)]
                        r1: Option<u64>,
                        #[serde(rename = "/result/results/2/entry/revision", default)]
                        r2: Option<u64>,
                    }
                    #[derive(Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Pinned {
                        id: u64,
                        revision: u64,
                    }
                    /// One search row, by its index.
                    struct Row {
                        mpn: Option<String>,
                        pinned: Option<Pinned>,
                        /// A folder's or the online library's id; none for
                        /// the project's.
                        library: Option<String>,
                        lineage: Option<String>,
                        revision: Option<u64>,
                    }
                    let h: Hits = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Hits::default(),
                    };
                    let rows = [
                        Row {
                            mpn: h.m0,
                            pinned: h.i0,
                            library: h.l0.or(h.o0),
                            lineage: h.s0,
                            revision: h.r0,
                        },
                        Row {
                            mpn: h.m1,
                            pinned: h.i1,
                            library: h.l1.or(h.o1),
                            lineage: h.s1,
                            revision: h.r1,
                        },
                        Row {
                            mpn: h.m2,
                            pinned: h.i2,
                            library: h.l2.or(h.o2),
                            lineage: h.s2,
                            revision: h.r2,
                        },
                    ];
                    let k = position(&state, entry.part);
                    let mut requests = Vec::new();
                    let mut fetch = false;
                    if let Some(p) = state.parts.get_mut(k) {
                        // The project's own Part first; else a folder's or
                        // the online library's, which is brought in.
                        let mut matching: Vec<Row> = rows
                            .into_iter()
                            .filter(|r| {
                                r.mpn
                                    .as_deref()
                                    .is_some_and(|m| m.eq_ignore_ascii_case(&p.mpn))
                            })
                            .collect();
                        matching.sort_by_key(|r| r.library.is_some());
                        if let Some(row) = matching.into_iter().next() {
                            p.known = clip(row.mpn.as_deref().unwrap_or_default());
                            match (row.library, row.pinned) {
                                (None, Some(pinned)) => {
                                    p.standing = Standing::Library;
                                    p.library_id = pinned.id;
                                    p.library_revision = pinned.revision;
                                }
                                (Some(library), _) if what == "lookup" => {
                                    if let (Some(lineage), Some(revision)) =
                                        (row.lineage, row.revision)
                                    {
                                        p.found_in = clip_to(&library, limits::NAME_BYTES);
                                        p.found_lineage = clip_to(&lineage, limits::NAME_BYTES);
                                        p.found_revision = revision;
                                        fetch = true;
                                    }
                                }
                                _ => {}
                            }
                            requests.push(Request::Record {
                                decisions: vec![decision(
                                    format!("part/{}/known", p.index),
                                    KIND_KNOWN,
                                    format!("Is {} in a library already?", p.mpn),
                                    answer(
                                        &p.known,
                                        "rule:library-search",
                                        "A part of the library carries this part number.".into(),
                                        Vec::new(),
                                        Confidence::High,
                                    ),
                                    Status::Settled,
                                )],
                            });
                        }
                    }
                    if fetch {
                        requests.extend(ask(&mut state, "fetch", entry.part, Phase::Deciding));
                    } else if state
                        .parts
                        .get(k)
                        .is_some_and(|p| p.standing == Standing::Library)
                    {
                        requests.extend(next_part(&mut state, k + 1));
                    } else {
                        requests.extend(ask(&mut state, "match", entry.part, Phase::Deciding));
                    }
                    requests
                }
                ("fetch", refusal) => {
                    // Brought in: the project's own Part now carries it.
                    // Refused: made from the file, and the parts item says
                    // why.
                    let k = position(&state, entry.part);
                    if let Some(p) = state.parts.get_mut(k) {
                        if let Some(refusal) = &refusal {
                            p.fetch_note = clip_to(&refusal.message, 160);
                        }
                        p.found_in.clear();
                        p.found_lineage.clear();
                    }
                    if refusal.is_none() {
                        ask(&mut state, "relookup", entry.part, Phase::Deciding)
                    } else {
                        ask(&mut state, "match", entry.part, Phase::Deciding)
                    }
                }
                (what @ ("match" | "recheck"), refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Matched {
                        #[serde(rename = "/chosen", default)]
                        chosen: Option<String>,
                        #[serde(rename = "/presets/*/fits", default)]
                        fits: Vec<bool>,
                        #[serde(rename = "/presets/*/name", default)]
                        names: Vec<String>,
                    }
                    let matched: Matched = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Matched::default(),
                    };
                    let fitting: Vec<String> = matched
                        .names
                        .iter()
                        .zip(&matched.fits)
                        .filter(|(_, f)| **f)
                        .map(|(n, _)| n.clone())
                        .collect();
                    let k = position(&state, entry.part);
                    let Some(p) = state.parts.get_mut(k) else {
                        return Ok((state, Vec::new()));
                    };
                    let mut ask_model = false;
                    match (what, matched.chosen) {
                        ("match", Some(chosen)) => {
                            p.standing = Standing::Generator;
                            p.preset = clip(&chosen);
                        }
                        ("match", None) if fitting.len() >= 2 => {
                            p.standing = Standing::Several;
                            p.preset = clip(&fitting[0]);
                            p.fits = fitting.iter().take(MAX_FITS).map(|f| clip(f)).collect();
                        }
                        ("match", None) if fitting.len() == 1 => {
                            p.standing = Standing::Generator;
                            p.preset = clip(&fitting[0]);
                        }
                        ("match", None) if !p.mpn.is_empty() => ask_model = true,
                        ("match", None) => p.standing = Standing::Open,
                        (_, Some(chosen)) => {
                            p.standing = Standing::Named;
                            p.preset = clip(&chosen);
                        }
                        (_, None) if fitting.len() == 1 => {
                            p.standing = Standing::Named;
                            p.preset = clip(&fitting[0]);
                        }
                        (_, None) => p.standing = Standing::Disagrees,
                    }
                    if ask_model {
                        ask(&mut state, "code", entry.part, Phase::Deciding)
                    } else {
                        next_part(&mut state, k + 1)
                    }
                }
                ("build", Some(refusal)) => {
                    let summary = format!("The build was refused: {}", refusal.message);
                    end(&mut state, Phase::Failed, Outcome::Failed, summary)
                }
                ("build", None) => {
                    #[derive(Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Footprint {
                        id: u64,
                        revision: u64,
                    }
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Built {
                        #[serde(rename = "/parts/*/part", default)]
                        part: Vec<u32>,
                        #[serde(rename = "/parts/*/footprint", default)]
                        footprints: Vec<Option<Footprint>>,
                        #[serde(rename = "/parts/*/library", default)]
                        library: Vec<bool>,
                        #[serde(rename = "/parts/*/refused", default)]
                        refused: Vec<Option<String>>,
                        #[serde(rename = "/report/*/code", default)]
                        codes: Vec<String>,
                        #[serde(rename = "/report/*/title", default)]
                        titles: Vec<String>,
                        #[serde(rename = "/report/*/count", default)]
                        counts: Vec<u64>,
                        #[serde(rename = "/report/*/refused", default)]
                        refusals: Vec<bool>,
                        #[serde(rename = "/summary", default)]
                        summary: String,
                    }
                    let built: Built = crate::decoded(&view, "the engine's reply")?;
                    state.built = built
                        .part
                        .iter()
                        .zip(&built.footprints)
                        .filter_map(|(p, f)| f.as_ref().map(|f| (*p, f.id, f.revision)))
                        .filter(|(p, _, _)| state.parts.iter().any(|x| x.index == *p))
                        .collect();
                    state.after = Vec::new();
                    for ((code, title), count) in
                        built.codes.iter().zip(&built.titles).zip(&built.counts)
                    {
                        add_finding(&mut state.after, code, "", title, *count, MAX_TEXT);
                    }
                    state.summary = clip(&built.summary);
                    state.refused = built
                        .counts
                        .iter()
                        .zip(&built.refusals)
                        .filter(|(_, refused)| **refused)
                        .map(|(count, _)| *count)
                        .sum();
                    // A library part the build could not place is made of the
                    // file's lands: open, and a finding in the build's words.
                    for ((index, placed), refused) in
                        built.part.iter().zip(&built.library).zip(&built.refused)
                    {
                        let at = position(&state, *index);
                        let Some(p) = state.parts.get_mut(at) else {
                            continue;
                        };
                        if p.standing != Standing::Library || *placed {
                            continue;
                        }
                        let why = refused
                            .clone()
                            .unwrap_or_else(|| "the library part could not be placed".into());
                        p.standing = Standing::Open;
                        p.fetch_note = clip_to(&why, MAX_NOTE);
                        let (subject, text, count) = (
                            p.first.clone(),
                            format!("{} {}: {why}", p.first, p.mpn),
                            u64::from(p.uses),
                        );
                        add_finding(
                            &mut state.after,
                            "library-not-placed",
                            &subject,
                            &text,
                            count,
                            MAX_NOTE,
                        );
                    }
                    // The build released the read: compare against a new one.
                    ask(&mut state, "reread", 0, Phase::Rereading)
                }
                ("reread", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Again {
                        #[serde(rename = "/handle", default)]
                        handle: String,
                    }
                    let again: Again = crate::decoded(&view, "the engine's reply")?;
                    state.source = again.handle;
                    next_compare(&mut state, 0)
                }
                ("reread", Some(_)) => next_compare_without(&mut state),
                ("compare", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Compared {
                        #[serde(rename = "/identical", default)]
                        identical: bool,
                    }
                    let compared: Option<Compared> = match refusal {
                        None => codec::read(view.as_bytes(), limit).ok(),
                        Some(_) => None,
                    };
                    let k = position(&state, entry.part);
                    if let Some(p) = state.parts.get_mut(k) {
                        p.copper = match compared {
                            Some(c) if c.identical => "identical".into(),
                            Some(_) => "differs".into(),
                            None => "unchecked".into(),
                        };
                    }
                    next_compare(&mut state, k + 1)
                }
                (_, _) => Vec::new(),
            };
            (state, requests)
        }
        (
            Some(mut state),
            Event::Model {
                id,
                answers,
                refusals,
                ..
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Package {
                code: String,
            }
            let code = answers
                .first()
                .and_then(|text| codec::read::<Package>(text.as_bytes(), limit).ok())
                .map(|p| clip(&p.code))
                .filter(|c| !c.is_empty());
            let k = position(&state, entry.part);
            let requests = match code {
                Some(code) => {
                    if let Some(p) = state.parts.get_mut(k) {
                        p.code = code;
                    }
                    ask(&mut state, "recheck", entry.part, Phase::Deciding)
                }
                None if state.attempt < state.attempts_code => {
                    let _ = refusals;
                    state.attempt += 1;
                    ask(&mut state, "code", entry.part, Phase::Deciding)
                }
                None => {
                    if let Some(p) = state.parts.get_mut(k) {
                        p.standing = Standing::Open;
                    }
                    next_part(&mut state, k + 1)
                }
            };
            (state, requests)
        }
        (Some(mut state), Event::Answer { id, .. }) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            state.open.remove(at);
            // Each item before the build takes one answer; the next follows.
            let requests = items(&mut state);
            (state, requests)
        }
        (
            Some(mut state),
            Event::Child {
                id,
                outcome,
                result,
                ledger,
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            let requests = child_ended(&mut state, entry.part, outcome, &result, &ledger);
            (state, requests)
        }
        (Some(state), Event::Input { .. } | Event::Changed { .. } | Event::Signal { .. }) => {
            (state, Vec::new())
        }
    };
    state.open.sort_by_key(|o| o.id);
    Ok((state, requests))
}

/// After the build, when the project could not be read again: nothing is
/// compared, and each generated part stays as it was decided.
fn next_compare_without(state: &mut State) -> Vec<Request> {
    for p in &mut state.parts {
        if !p.preset.is_empty() && p.copper.is_empty() {
            p.copper = "unchecked".into();
        }
    }
    let past = state.parts.len();
    next_compare(state, past)
}

/// The plugin, as the SDK exports it.
pub struct KicadImport;

impl Plugin for KicadImport {
    type State = State;
    const ID: &'static str = "kicad-import";
    const VERSION: u32 = 1;
    const TITLE: &'static str = "KiCad import";
    const LICENCE: &'static str = "MIT OR Apache-2.0";

    fn step(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
        step(state, event)
    }
}

export_plugin!(KicadImport);

#[cfg(test)]
mod tests {
    use super::*;

    /// A findings table is keyed by its shown title. A finding is one by its
    /// code, subject and whole text: met again, it is one row, counts summed.
    /// Two findings whose texts differ only past the clip point, or name
    /// other parts in the same words, stay two rows with titles of their own.
    #[test]
    fn findings_are_one_row_each_by_their_whole_text_and_subject() -> Result<(), String> {
        let mut list = Vec::new();
        let same = "R1 10k: the built copper differs from the file's";
        add_finding(&mut list, "copper.differs", "R1", same, 2, MAX_TEXT);
        add_finding(&mut list, "copper.differs", "R1", same, 3, MAX_TEXT);
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].count, 5);
        // The same words about another part: another finding.
        add_finding(&mut list, "copper.differs", "R2", same, 1, MAX_TEXT);
        // Two texts alike for longer than the clip, then different.
        let long = "x".repeat(MAX_TEXT);
        let (a, b) = (format!("{long} first"), format!("{long} second"));
        add_finding(&mut list, "board.note", "", &a, 1, MAX_TEXT);
        add_finding(&mut list, "board.note", "", &b, 1, MAX_TEXT);
        assert_eq!(list.len(), 4, "{list:?}");
        let mut titles: Vec<&str> = list.iter().map(|f| f.title.as_str()).collect();
        assert!(titles.iter().all(|t| t.len() <= MAX_TEXT), "{titles:?}");
        titles.sort_unstable();
        titles.dedup();
        assert_eq!(
            titles.len(),
            4,
            "every row has a title of its own: {list:?}"
        );
        // The table shows them as listed, its title counting the rows.
        #[derive(Deserialize, Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct Data {
            title: String,
            summary: String,
            rows: Vec<Finding>,
        }
        let data: Data = codec::decode(
            findings_data("What the build found", &list).as_bytes(),
            1 << 16,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(data.rows, list);
        assert_eq!(data.title, "What the build found ─ 4");
        Ok(())
    }

    #[test]
    fn a_long_text_is_clipped_on_a_character_boundary() {
        let long = "µ".repeat(40);
        let clipped = clip(&long);
        assert!(clipped.len() <= MAX_TEXT);
        assert!(clipped.chars().all(|c| c == 'µ'));
    }

    #[test]
    fn a_generated_chip_passive_is_one_group_row() {
        let part = Part {
            index: 0,
            prefix: "R".into(),
            value: "10k".into(),
            mpn: String::new(),
            uses: 4,
            first: "R1".into(),
            standing: Standing::Generator,
            known: String::new(),
            library_id: 0,
            library_revision: 0,
            found_in: String::new(),
            found_lineage: String::new(),
            found_revision: 0,
            fetch_note: String::new(),
            preset: "chip/chip-0603".into(),
            fits: Vec::new(),
            code: String::new(),
            copper: String::new(),
            file: String::new(),
            link: false,
            sheet: String::new(),
            sheet_page: 0,
            manufacturer: String::new(),
            child: String::new(),
            child_note: String::new(),
        };
        assert!(passive(&part));
        let open = Part {
            standing: Standing::Open,
            ..part
        };
        assert!(!passive(&open));
    }

    use sparksmith_generator_sdk::step::wire::{Host, Refusal};

    fn started() -> Result<(State, Vec<Request>), String> {
        step(
            None,
            Event::Start {
                inputs: r#"{"project":{"title":"demo"}}"#.into(),
                policies: "{}".into(),
                host: Host {
                    window: true,
                    vision: false,
                },
                via: String::new(),
            },
        )
    }

    /// A run started and its new project made: the read is asked next.
    fn start() -> Result<(State, Vec<Request>), String> {
        let (state, requests) = started()?;
        let (id, entry, _) = called(&requests).ok_or("a new project")?;
        if entry != "project.new" {
            return Err(format!("first {entry}, not project.new"));
        }
        reply(state, id, r#"{"/revision":2}"#)
    }

    /// The import starts by making its new project, and reads nothing
    /// before it is made: when the person keeps their open project (the
    /// new one is refused), the run ends having changed nothing.
    #[test]
    fn the_import_makes_its_new_project_first_or_does_nothing() -> Result<(), String> {
        let (state, requests) = started()?;
        assert_eq!(requests.len(), 1);
        let (id, entry, _) = called(&requests).ok_or("a new project")?;
        assert_eq!(entry, "project.new");
        let (state, requests) = step(
            Some(state),
            Event::Reply {
                id,
                handle: String::new(),
                view: String::new(),
                cut: false,
                revision: None,
                refusal: Some(Refusal {
                    code: "file.kept".into(),
                    message: "The person kept their open project.".into(),
                }),
            },
        )?;
        assert_eq!(state.phase, Phase::Cancelled);
        assert!(called(&requests).is_none(), "nothing read or built");
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, Request::Done { summary, .. }
                if summary.contains("nothing was imported"))),
            "{requests:?}"
        );
        let (_, requests) = start()?;
        let (_, entry, _) = called(&requests).ok_or("a read")?;
        assert_eq!(entry, "kicad.read");
        Ok(())
    }

    fn reply(state: State, id: u32, view: &str) -> Result<(State, Vec<Request>), String> {
        step(
            Some(state),
            Event::Reply {
                id,
                handle: "blob:1".into(),
                view: view.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )
    }

    /// The one call among `requests`: its id, entry and parameters.
    fn called(requests: &[Request]) -> Option<(u32, String, String)> {
        requests.iter().find_map(|r| match r {
            Request::Call {
                id, entry, params, ..
            } => Some((*id, entry.clone(), params.clone())),
            _ => None,
        })
    }

    /// A part number found in a library folder (or the online library) is
    /// brought into the project, then found among the project's own Parts
    /// and placed as that part: one lookup over every library.
    #[test]
    fn a_folder_s_part_is_brought_in_and_placed_as_that_part() -> Result<(), String> {
        let (state, requests) = start()?;
        let (id, entry, _) = called(&requests).ok_or("a read")?;
        assert_eq!(entry, "kicad.read");
        let (state, requests) = reply(
            state,
            id,
            r#"{"/handle":"kicad-1","/parts/*/index":[0],"/parts/*/prefix":["U"],"/parts/*/value":["Regulator"],"/parts/*/part_number":["EXR-6DBVR"],"/parts/*/uses":[["U1"]]}"#,
        )?;
        let (id, entry, params) = called(&requests).ok_or("a lookup")?;
        assert_eq!(entry, "library.search");
        // Every library: the plain part number, as part design's step 0.
        assert!(params.contains(r#""query":"EXR-6DBVR""#), "{params}");
        let (state, requests) = reply(
            state,
            id,
            r#"{"/result/results/0/entry/mpn":"EXR-6DBVR","/result/results/0/entry/source/library":"000000000000000000000000000000a2","/result/results/0/entry/source_lineage":"000000000000000000000000000000b7","/result/results/0/entry/revision":2}"#,
        )?;
        let (id, entry, params) = called(&requests).ok_or("a fetch")?;
        assert_eq!(entry, "library.import_from_folder");
        assert!(params.contains(r#""revision":2"#), "{params}");
        let (state, requests) = reply(state, id, "")?;
        let (id, entry, params) = called(&requests).ok_or("a second lookup")?;
        assert_eq!(entry, "library.search");
        assert!(
            params.contains("src:project kind:part EXR-6DBVR"),
            "{params}"
        );
        let (state, _) = reply(
            state,
            id,
            r#"{"/result/results/0/entry/mpn":"EXR-6DBVR","/result/results/0/entry/implements":{"id":41,"revision":1}}"#,
        )?;
        let part = state.parts.first().ok_or("the part")?;
        assert_eq!(part.standing, Standing::Library);
        assert_eq!((part.library_id, part.library_revision), (41, 1));
        Ok(())
    }

    /// A part number the model names a package for, whose lands one preset
    /// of that package fits, is made with it, unverified until the copper.
    #[test]
    fn a_named_package_that_fits_is_taken_unverified() -> Result<(), String> {
        let (state, requests) = start()?;
        let (id, _, _) = called(&requests).ok_or("a read")?;
        let (state, requests) = reply(
            state,
            id,
            r#"{"/handle":"kicad-1","/parts/*/index":[0],"/parts/*/prefix":["U"],"/parts/*/value":["Amp"],"/parts/*/part_number":["EXA-5"],"/parts/*/uses":[["U1"]]}"#,
        )?;
        let (id, _, _) = called(&requests).ok_or("a lookup")?;
        let (state, requests) = reply(state, id, "{}")?;
        let (id, entry, _) = called(&requests).ok_or("a match")?;
        assert_eq!(entry, "library.match_generators");
        let (state, requests) = reply(
            state,
            id,
            r#"{"/presets/*/fits":[false,false],"/presets/*/name":["a/x","b/y"]}"#,
        )?;
        let asked = requests
            .iter()
            .find_map(|r| match r {
                Request::Model { id, values, .. } => Some((*id, values.clone())),
                _ => None,
            })
            .ok_or("a model request")?;
        assert_eq!(asked.1, r#"{"attempt":"1","part_number":"EXA-5"}"#);
        let (state, requests) = step(
            Some(state),
            Event::Model {
                id: asked.0,
                answers: vec![r#"{"code":"SOT-23-5"}"#.into()],
                handles: vec!["blob:2".into()],
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        let (id, entry, params) = called(&requests).ok_or("a recheck")?;
        assert_eq!(entry, "library.match_generators");
        assert!(params.contains(r#""package":"SOT-23-5""#), "{params}");
        let (state, _) = reply(
            state,
            id,
            r#"{"/chosen":"tabbed/tabbed-sot-23-5","/presets/*/fits":[true],"/presets/*/name":["tabbed/tabbed-sot-23-5"]}"#,
        )?;
        let part = state.parts.first().ok_or("the part")?;
        assert_eq!(part.standing, Standing::Named);
        let made = make_decision(part);
        assert_eq!(made.status, Status::Unverified);
        Ok(())
    }
}
