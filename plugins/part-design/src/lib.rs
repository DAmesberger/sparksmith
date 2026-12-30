//! Part design: a part from its datasheets, one decision at a time, each
//! checked against the source (`docs/design/decision-engine.md`, "Part
//! design: how the library fills").
//!
//! The first steps choose and verify the package.
//!
//! 0. **Already made?** A rule: the library is searched for the part
//!    number. A part that carries it ends the run: nothing is made twice.
//! 1. **The pages.** The model finds the pin table, the drawing, the land
//!    pattern and the ordering table in the datasheets' outlines; a rule
//!    holds each page to its document.
//! 2. **The package.** The model reads the package's code off the drawing
//!    and ordering pages; a rule holds that the code is written there.
//! 3. **Does a generator fit?** An engine check, the one matching there is:
//!    `library.match_generators` says which presets carry the code and have
//!    the terminal count. One: it is taken. Several: the person chooses.
//!    None: the package goes to its drawing; a preset the code names
//!    that misses one value is offered beside the drawing (a near fit).
//!    Working it out from the drawing is not built yet: the run ends
//!    there, saying the package was not made.
//! 4. **The generator as a tool.** The model reads the values the drawing
//!    states and gives them by the generator's parameter keys; the
//!    generator makes the component, symbol, package, footprint, binding
//!    and 3D model in one call. What the generator refuses goes back to
//!    the model with the generator's words.
//! 5. **The lands against the drawing.** `library.compare_lands` holds the
//!    made footprint to what the land pattern states. A mismatch goes back
//!    to the model with the values that differ, and the part is made again
//!    in place; one that stays is recorded, unverified, with its words.
//!
//! Then the pins and their functions (`pins.rs`), and, once they are
//! applied, their defaults, device modes, rule scripts and markings.
//! A reviewed reference circuit can accompany the part. Ratings and a
//! source reference go on the orderable Part before the checks and review.
//!
//! The module is one pure function ([`step`]). Every effect is the
//! host's; the state keeps what is open and a few values, the ledger and
//! the pages' text stay with the host.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

/// What a handler reads, decoded; or the run ended as failed with the
/// codec's words ([`decoded`], [`unreadable`]). For the handlers that
/// return their requests; [`steps`] itself uses `?`, refusing the step.
macro_rules! decode {
    ($state:expr, $text:expr, $what:expr) => {
        match crate::decoded(&$text, $what) {
            Ok(value) => value,
            Err(why) => return crate::unreadable($state, why),
        }
    };
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct ReviewNote {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    pub message: String,
}

impl State {
    /// Keep a bounded, machine-readable list even for large pin tables.
    fn flag(&mut self, code: &'static str, pin: Option<String>, message: String) {
        if self
            .review_notes
            .iter()
            .any(|n| n.code == code && n.pin == pin)
        {
            return;
        }
        let note = match self.review_notes.len() {
            0..=15 => ReviewNote {
                code: code.into(),
                pin,
                message: cut_to(&message, 384),
            },
            16 => ReviewNote {
                code: "review.truncated".into(),
                pin: None,
                message: "Additional concerns were found. Inspect the full workflow and drafts."
                    .into(),
            },
            _ => return,
        };
        self.review_notes.push(note);
    }
}

mod blueprints;
mod custom_pkg;
mod devmodes;
mod forms;
#[allow(dead_code)]
mod lengths;
mod marking;
mod modes;
mod pins;
mod publish;
mod ratings;
mod rows;
mod rules;
mod values;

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
pub const STATE_VERSION: u32 = 1;

/// The decision kinds, as the manifest declares them.
pub const KIND_KNOWN: &str = "part.known";
pub const KIND_PAGES: &str = "pages";
pub const KIND_CODE: &str = "package.code";
pub const KIND_GENERATOR: &str = "package.generator";
pub const KIND_VALUES: &str = "package.values";
pub const KIND_LANDS: &str = "package.lands";

/// The item layout that shows how the made lands differ from the drawing
/// (`data/items/lands.json`), and its two actions.
const LANDS_LAYOUT: &str = "lands";
/// The lengths a land pattern may state: the compared value each belongs
/// to (as `library.compare_lands` names it), where it is in the model's
/// answer, and its name in words.
const STATED: [(&str, &str, &str); 6] = [
    ("pitch", "/stated/pitch/value", "the pitch"),
    ("row_span", "/stated/row_span/value", "the row span"),
    ("pad", "/stated/pad/width", "a land's width"),
    ("pad", "/stated/pad/length", "a land's length"),
    (
        "exposed_pad",
        "/stated/exposed_pad/width",
        "the exposed pad's width",
    ),
    (
        "exposed_pad",
        "/stated/exposed_pad/length",
        "the exposed pad's length",
    ),
];
/// The longest words kept around a value a page prints.
const MAX_QUOTE: usize = 160;
const APPLY: &str = "apply";
const KEEP: &str = "keep";

/// The value of the generator decision when no preset makes the package:
/// it goes to its drawing.
pub const FROM_DRAWING: &str = "none";
/// The result's `path` when the package went to its drawing.
pub const PATH_FROM_DRAWING: &str = "from-drawing";
/// The fitting generators a card shows at once; the card says how many
/// more fit and offers the next ones. None is ever dropped.
const CHOICES_SHOWN: usize = 12;
/// A preset found by the part number alone, held to the drawing: each
/// length the model read off it against the preset's own. Settled when at
/// least one agrees and none differs; unverified, naming each difference,
/// otherwise. None for a preset the package code chose.
fn held_to_drawing(state: &State) -> Option<Decision> {
    if !state.code_none || state.generator.is_empty() || state.family.is_some() {
        return None;
    }
    let mut agree = Vec::new();
    let mut differ = Vec::new();
    for (key, own) in &state.preset_lengths {
        if let Some(lengths::Param::Whole(read)) = state.read_params.get(key) {
            if read == own {
                agree.push(format!("{key} {} mm", values::mm(*own)));
            } else {
                differ.push(format!(
                    "{key}: the drawing {} mm, the preset {} mm",
                    values::mm(*read),
                    values::mm(*own)
                ));
            }
        }
    }
    // A body is held by its outline: where the preset has a width and a
    // length, both must be read off the drawing and agree; else at least
    // one value.
    let outline: Vec<&str> = ["width", "length"]
        .into_iter()
        .filter(|key| state.preset_lengths.contains_key(*key))
        .collect();
    let unread: Vec<&str> = outline
        .iter()
        .filter(|key| !matches!(state.read_params.get(**key), Some(lengths::Param::Whole(_))))
        .copied()
        .collect();
    let held = !agree.is_empty() && differ.is_empty() && unread.is_empty();
    let why = if held {
        format!(
            "One preset's declared name leads the part number {}; the drawing's values agree with it: {}.",
            part_number(&state.part),
            agree.join(", ")
        )
    } else if differ.is_empty() && !unread.is_empty() {
        format!(
            "One preset's declared name leads the part number {}; the drawing's {} could not be read to hold it, so it is unchecked.",
            part_number(&state.part),
            unread.join(" and ")
        )
    } else if differ.is_empty() {
        format!(
            "One preset's declared name leads the part number {}; no value read off the drawing could hold it.",
            part_number(&state.part)
        )
    } else {
        format!(
            "One preset's declared name leads the part number {}, but the drawing differs: {}.",
            part_number(&state.part),
            differ.join("; ")
        )
    };
    let choice = Choice {
        generator: state.generator.clone(),
        preset: state.preset.clone(),
    }
    .value();
    Some(generator_decision(
        state,
        Some(answer(
            &choice,
            "check:library.match_generators",
            pins::cut(why),
            vec![verified(
                "held-to-drawing",
                held,
                &pins::cut(differ.join("; ")),
            )],
            if held {
                Confidence::High
            } else {
                Confidence::Low
            },
        )),
        if held {
            Status::Settled
        } else {
            Status::Unverified
        },
    ))
}

/// The package code the model gives when the pages print none.
const NO_CODE: &str = "none";
/// The candidate that shows the next page of fitting generators.
const MORE_CHOICES: &str = "more";
/// The longest text of a length the model may give (`0.95mm`).
const MAX_LENGTH_TEXT: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Inputs {
    part: String,
    datasheets: Vec<Sheet>,
    /// The person's own artwork for the marking, a file the run holds.
    #[serde(default)]
    artwork: Vec<marking::HeldFile>,
    /// The artwork's licence: an SPDX id or the owner's terms.
    #[serde(default)]
    artwork_licence: String,
}

/// One attached document, as the host gives a `files` input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Sheet {
    pub title: String,
    pub pages: u32,
}

/// The part of the harness's policies this plugin reads: how often the
/// model is asked for a decision before the run gives it up.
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
    #[serde(default)]
    methods: Vec<Method>,
    /// What happens to an answer no verifier bears out: `mark`, `ask` or
    /// `block`.
    #[serde(default)]
    unverified: String,
}

/// One way a decision may be answered, as the host's policy states it.
/// Externally tagged as the host writes it, so no untagged buffering.
#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(rename_all = "snake_case")]
enum Method {
    Rule(sparksmith_generator_sdk::step::serde::de::IgnoredAny),
    Check(sparksmith_generator_sdk::step::serde::de::IgnoredAny),
    Generate(sparksmith_generator_sdk::step::serde::de::IgnoredAny),
    Model {
        prompt: String,
        #[serde(default)]
        samples: u32,
    },
    Person,
}

/// The samples of the policy's vote on the pin rows the rules leave
/// unsettled: its `pin-vote` model method; 0 when it has none.
fn vote_samples(policies: &Policies) -> u32 {
    policies
        .decisions
        .get(pins::KIND_PINS)
        .into_iter()
        .flat_map(|policy| &policy.methods)
        .find_map(|method| match method {
            Method::Model { prompt, samples } if prompt == pins::VOTE_PROMPT => Some(*samples),
            _ => None,
        })
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The run has ended and its summary waits for the ledger's count
    /// of the questions left open.
    Ending,
    Lookup,
    Outlines,
    Pages,
    Reading,
    Package,
    Verifying,
    Matching,
    Choosing,
    Describing,
    Values,
    Making,
    Checking,
    Comparing,
    Asking,
    CustomPackage,
    CustomBody,
    PinText,
    Pins,
    PinCite,
    PinEdit,
    PinCount,
    PinPreview,
    PinVote,
    PinCheck,
    PinFix,
    PinApply,
    Modes,
    Devices,
    Rules,
    Marking,
    PartNumber,
    Manufacturer,
    PartDraft,
    Checks,
    Review,
    Publish,
    Done,
    Cancelled,
    Failed,
}

/// A request the plugin waits on: what it is, and for an outline the
/// sheet it reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub id: u32,
    pub what: String,
    pub sheet: u32,
}

/// The pages the model found; 0 for one the datasheet does not have.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Pages {
    pub document: String,
    /// The pin table's first page.
    pub pin_table: u32,
    /// Its last page, when it runs on over the next pages; 0 when it fits
    /// on its first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pin_table_last: u32,
    pub drawing: u32,
    pub land_pattern: u32,
    pub ordering: u32,
    /// The datasheet holding `ordering` when it is another datasheet than `document`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ordering_document: String,
    /// The function tables that print each function's own type (an IO MUX
    /// table, a low-power one), when the pin table prints one type a pin;
    /// each a page of a document given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub function_tables: Vec<FunctionTable>,
    /// The pages of `document` that state the device's modes (boot or
    /// strapping modes, a debug mode), when it has them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ratings: Vec<u32>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reference_circuit: u32,
}

/// A page that prints each function's own type, in its document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct FunctionTable {
    pub document: String,
    pub page: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The most pages a pin table may run over.
pub const MAX_PIN_TABLE_PAGES: u32 = 32;

/// Normalize an event's `actor` (`"agent"` stays `"agent"`, empty/legacy or
/// `"person"` resolves to `"person"`).
pub(crate) fn respondent(actor: &str) -> &'static str {
    if is_agent(actor) { "agent" } else { "person" }
}

pub(crate) fn is_agent(actor: &str) -> bool {
    actor.trim().eq_ignore_ascii_case("agent")
}

pub(crate) fn actor_phrase(actor: &str) -> &'static str {
    if is_agent(actor) {
        "the agent"
    } else {
        "the person"
    }
}

impl Pages {
    /// The pin table's pages as `document_text` takes them: `14`, or
    /// `14-15` for a table that runs on.
    pub fn pin_pages(&self) -> String {
        if self.pin_table_last > self.pin_table {
            format!("{}-{}", self.pin_table, self.pin_table_last)
        } else {
            self.pin_table.to_string()
        }
    }

    /// Each page of the pin table, first to last.
    pub fn pin_page_list(&self) -> Vec<u32> {
        if self.pin_table == 0 {
            return Vec::new();
        }
        (self.pin_table..=self.pin_table_last.max(self.pin_table)).collect()
    }

    /// Cited package-drawing / land-pattern pages (deduplicated, non-zero).
    pub fn package_page_list(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for p in [self.drawing, self.land_pattern] {
            if p > 0 && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }

    /// [`Self::pin_pages_words`] at the start of a sentence, with the verb
    /// that agrees: `Page 14 states`, `Pages 14 to 15 state`.
    pub fn pin_pages_state(&self) -> String {
        if self.pin_table_last > self.pin_table {
            format!("Pages {} to {} state", self.pin_table, self.pin_table_last)
        } else {
            format!("Page {} states", self.pin_table)
        }
    }

    /// The same in words: `page 14`, or `pages 14 to 15`.
    pub fn pin_pages_words(&self) -> String {
        if self.pin_table_last > self.pin_table {
            format!("pages {} to {}", self.pin_table, self.pin_table_last)
        } else {
            format!("page {}", self.pin_table)
        }
    }

    /// The function tables' pages by document, in order: each document
    /// once, with its pages as `document_text` takes them (`23, 25`).
    pub fn function_reads(&self) -> Vec<(String, String)> {
        let mut reads: Vec<(String, String)> = Vec::new();
        for table in &self.function_tables {
            match reads.iter_mut().find(|(d, _)| *d == table.document) {
                Some((_, pages)) => *pages = format!("{pages}, {}", table.page),
                None => reads.push((table.document.clone(), table.page.to_string())),
            }
        }
        reads
    }

    /// The function table a function cites by its page, else the first.
    pub fn function_table(&self, page: u32) -> Option<&FunctionTable> {
        self.function_tables
            .iter()
            .find(|t| t.page == page)
            .or_else(|| self.function_tables.first())
    }

    /// The document that holds the ordering table (`ordering_document` when
    /// set to another datasheet, otherwise `document`).
    pub fn ordering_doc(&self) -> &str {
        if self.ordering_document.is_empty() {
            &self.document
        } else {
            &self.ordering_document
        }
    }

    /// Whether `ordering` lives in a different datasheet than `document`.
    pub fn has_separate_ordering_doc(&self) -> bool {
        self.ordering > 0
            && !self.ordering_document.is_empty()
            && self.ordering_document != self.document
    }
}

/// A generator and its preset that carries the package's code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub generator: String,
    pub preset: String,
}

impl Choice {
    /// The choice as a decision's value: `generator/preset`.
    fn value(&self) -> String {
        format!("{}/{}", self.generator, self.preset)
    }
}

/// What the plugin remembers: what is open and the few values later steps
/// need. No page text, no settled decisions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct State {
    pub v: u32,
    pub phase: Phase,
    pub part: String,
    pub sheets: Vec<Sheet>,
    /// How often the model is asked for the pages and for the code.
    pub attempts_pages: u32,
    pub attempts_code: u32,
    pub attempts_values: u32,
    pub attempt: u32,
    /// Why the last answer was refused, for the next request.
    pub note: String,
    pub next_id: u32,
    pub open: Vec<Open>,
    /// The handles of the outlines, in the sheets' order.
    pub outlines: Vec<String>,
    pub pages: Pages,
    /// The handle of the drawing and ordering pages' text.
    pub text: String,
    pub code: String,
    pub terminals: u32,
    /// The lead pitch as the drawing states it, a length in text with its
    /// unit; empty when the drawing states none.
    pub pitch: String,
    /// The current page of presets for the person's choice (at most
    /// [`CHOICES_SHOWN`], so state stays bounded regardless of catalog size).
    pub choices: Vec<Choice>,
    /// Total fitting (or near-fit) presets across all pages.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub choices_total: u32,
    /// Whether `library.match_generators` matched by explicit package/part
    /// name rather than generic terminal/pitch/form criteria alone.
    #[serde(default, skip_serializing_if = "is_false")]
    pub choices_named: bool,
    /// Held reply handle of `library.match_generators`, for reading further
    /// pages when the person asks for more presets.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub match_handle: String,
    /// No preset fits, and [`Self::choices`] are the near fits: what each
    /// misses, in the same order (`pitch`). Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub near: Vec<String>,
    /// The package's form as the model read it off the drawing (a key of
    /// `data/maps/forms.json`, or an unsupported/unread form marker); empty
    /// when it gave none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub form: String,
    /// Physical PCB mounting style read off the mechanical drawing
    /// (`surface_mount`, `through_hole`, or `mixed`); empty when not stated.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mounting: String,
    /// True when the model explicitly requested ground-up custom package
    /// authoring (e.g. stepped/polygonal thermal copper beyond any generator).
    #[serde(default, skip_serializing_if = "is_false")]
    pub custom_requested: bool,
    /// Ground-up custom package & native SolidCraft 3D body authoring state.
    #[serde(default, skip_serializing_if = "custom_pkg::CustomPkgWork::is_default")]
    pub custom: custom_pkg::CustomPkgWork,
    /// Whether the mechanical drawing was read cleanly (code verified on the
    /// page or geometry values extracted), distinguishing an unsupported
    /// package form from an unread drawing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub drawing_read: bool,
    /// Generator names compatible with [`Self::form`] from
    /// `data/maps/forms.json`, loaded before preset matching. `None` when no
    /// form was checked; `Some(vec![])` when the form is unsupported by every
    /// shipped generator (fail closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_generators: Option<Vec<String>>,
    /// Parameter constraints (`set` in `data/maps/forms.json`, e.g.
    /// `construction = flat` or `sides = two`) required by [`Self::form`] when
    /// validating a matched preset's parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub form_constraints: BTreeMap<String, String>,
    /// Diagnostic code recorded when a package could not be made from its
    /// drawing (`unsupported_package_form` or `unread_drawing`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub form_diagnostic: String,
    /// No preset makes the package: the family that makes its form, with
    /// no preset. None on the generator path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<forms::Family>,
    /// Where the made lands come from on that route: `printed` (the land
    /// pattern the datasheet prints) or `estimate` (the generator's own),
    /// with why for an estimate.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lands_basis: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lands_why: String,
    /// The pages print no package code (a module): the generator is found
    /// by the part number.
    #[serde(default)]
    pub code_none: bool,
    /// The chosen preset's own lengths, in nanometres, by key.
    #[serde(default)]
    pub preset_lengths: BTreeMap<String, i64>,
    /// Which page of [`CHOICES_SHOWN`] choices the card shows.
    #[serde(default)]
    pub choice_page: u32,
    /// The generator that makes the package and its preset, once decided.
    pub generator: String,
    pub preset: String,
    /// The handles of the generator's parameters and of the values read
    /// off the drawing.
    pub described: String,
    pub values: String,
    /// The handle of the drawing's and the land pattern's text: what the
    /// values are read off.
    #[serde(default)]
    pub values_text: String,
    /// The generator's parameters a drawing states, one line each with the
    /// preset's value, for the values request; and which are lengths.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub param_list: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lengths: Vec<String>,
    /// The model's values in the generator's units, converted by the
    /// plugin from what it read as printed.
    #[serde(default)]
    pub read_params: BTreeMap<String, lengths::Param>,
    /// The made part's root and its footprint, as the generator reported
    /// them; 0 until it is made.
    pub root_id: u64,
    pub root_revision: u64,
    pub footprint_id: u64,
    pub footprint_revision: u64,
    /// The hash of the generator parameters of the answer in hand, and of
    /// those the part was last made with: an answer that changes only what
    /// the land pattern states is compared again, not made again.
    pub asked_params: String,
    pub made_params: String,
    /// The stated lengths against their page: `found` (the page prints
    /// each), `missing` (it does not print one), `no-text` (the page has
    /// no text to check against), `none` (no length is stated); empty
    /// before the check.
    pub on_page: String,
    /// The engine's words for each stated length the page does not print,
    /// and for each that could not be checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_printed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<String>,
    /// By compared value: the page's words around a stated length.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub printed: BTreeMap<String, String>,
    /// Length parameters read off the drawing (when made from a family with
    /// no preset), in nanometres, to hold against the drawing page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drawn_check: Vec<(String, i64)>,
    /// Printed `[min, max]` bounds (in nanometres) for range-only length
    /// parameters with no printed nominal, so `drawn_check` verifies the
    /// printed endpoints rather than the unprinted midpoint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub drawn_bounds: BTreeMap<String, [i64; 2]>,
    /// Whether the person is asked when the made lands differ from what
    /// the land pattern states (the values' policy: `unverified` is `ask`).
    pub ask_lands: bool,
    /// The person chose the preset's own values after the generator
    /// refused those read off the drawing.
    #[serde(default)]
    pub preset_only: bool,
    /// Who refused the values last: the generator (true), or the model,
    /// whose answers never fit the request (false).
    #[serde(default)]
    pub values_by_generator: bool,
    /// The values the person gives, by parameter, in nanometres.
    #[serde(default)]
    pub person_params: BTreeMap<String, i64>,
    /// The open values item's id; 0 when none.
    #[serde(default)]
    pub values_item: u32,
    /// The generator's last words on the person's values; empty: it
    /// takes them.
    #[serde(default)]
    pub values_check: String,
    /// The data of the item that shows the difference, while it is open.
    pub differ: String,
    /// How often the person chose the drawing's values on that item, and
    /// what it showed when they last did: an 'apply' round counts like
    /// the model's attempts, and one that ends with the same difference
    /// made no progress.
    #[serde(default)]
    pub applied: u32,
    #[serde(default)]
    pub differ_applied: String,
    /// How the lands compare with the drawing: empty until compared, then
    /// `match`, `mismatch`, `kept` (they differ and the person kept them)
    /// or `unchecked`.
    pub lands: String,
    pub tokens: u64,
    /// How often the model is asked for the pin table.
    #[serde(default)]
    pub attempts_pins: u32,
    /// The handle of the pin table's page text.
    #[serde(default)]
    pub pin_text: String,
    /// The working pinout document's handle (`assist.pinout_edit`).
    #[serde(default)]
    pub pin_doc: String,
    /// True when the pin-table page returned no searchable text (image-only
    /// datasheet): rows are written with each pin marked unverified rather
    /// than refused as "not printed".
    #[serde(default, skip_serializing_if = "is_false")]
    pub pin_page_blind: bool,
    /// True when the pin-table page is a sparse-text diagram (headings/captions
    /// only, zero matching pin labels) so extracted rows rely on visual review
    /// rather than hard refusal against empty text.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pin_page_diagram: bool,
    /// Rendered page image handles (`assist.document_page`) for pin pages whose
    /// extracted text lacked a usable pin table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pin_images: Vec<String>,
    /// Page numbers corresponding to `pin_images`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pin_image_pages: Vec<u32>,
    /// True once the `pins` model step was answered with `pin_images` in context.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pin_page_image_read: bool,
    /// True after `pages/revise` explicitly escalated the current pin chunk to
    /// `page_image` visual reading (post-exhaustion escape hatch).
    #[serde(default, skip_serializing_if = "is_false")]
    pub pin_page_image_forced: bool,
    /// True if any chunk of the pin table was accepted via `page_image`, so
    /// `pins/table` remains explicitly `unverified` even across multi-chunk runs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub any_pin_page_image: bool,
    /// Consecutive invalid answers on `pages/revise`, bounding retries.
    #[serde(default)]
    pub page_revise_invalid: u8,
    /// Consecutive invalid answers on `pages/ordering-admissibility`, bounding retries.
    #[serde(default)]
    pub early_ordering_invalid: u8,
    /// Whether the host supports vision / rendered page images.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_vision: bool,
    /// True when the title/ordering page returned no searchable text (image-only
    /// datasheet) so MPN and manufacturer confirmation relies on visual review.
    #[serde(default, skip_serializing_if = "is_false")]
    pub number_page_blind: bool,
    /// The parameters of the next `assist.pinout_edit`, while it is out.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_edit: String,
    /// A row too large for one edit: the handle of the model's answer it
    /// came in, read again for each edit that adds the rest of its
    /// functions (the functions themselves would pass the state's bound).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_answer: String,
    /// The terminal count read off the pages (0: none), kept when the
    /// pins are held to the made package's own count.
    #[serde(default)]
    pub count_said: u32,
    /// How many of that row's functions the first edit carried.
    #[serde(default)]
    pub pin_kept: u32,
    /// The edits that add the row's other functions: how many there are,
    /// and how many have been written.
    #[serde(default)]
    pub pin_more: u32,
    #[serde(default)]
    pub pin_more_sent: u32,
    /// The pin table's rows read and written so far: the next chunk
    /// starts after this row.
    #[serde(default)]
    pub chunk: u32,
    /// Rows the next chunk asks for; 0: [`pins::CHUNK`].
    #[serde(default)]
    pub rows_per: u32,
    /// Rows the chunk after a written one may ask for, as measured.
    #[serde(default)]
    pub next_per: u32,
    /// The made package's revision, which the pins are held to; 0 until made.
    #[serde(default)]
    pub package_id: u64,
    #[serde(default)]
    pub package_revision: u64,
    /// The pins: empty, `applied`, `read` (not applied) or `unread`.
    #[serde(default)]
    pub pins: String,
    /// Each stage's outcome as it stands, in the order the stages ran
    /// ([`report`]); the result's `stages`.
    #[serde(default)]
    pub stages: Vec<StageReport>,
    /// The run's end while the ledger is read for the questions left open.
    #[serde(default)]
    pub ending: Option<Ending>,
    /// The open questions are counted: the end that follows is the run's.
    #[serde(default)]
    pub counted: bool,
    /// The bundle's type-code map (`data/maps/type-codes.json`), once read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub type_map: BTreeMap<String, Vec<String>>,
    /// The map's strict reading of a function's own printed type.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fn_map: BTreeMap<String, Vec<String>>,
    /// The handles of the function tables' text, a document each; empty
    /// for one that could not be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fn_texts: Vec<String>,
    /// Of those, how many the chunk's functions have been held to.
    #[serde(default)]
    pub fn_cited: u32,
    /// Each function type of the chunk found on a function table so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fn_found: Vec<bool>,
    /// The rows of the chunk being checked against its page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_rows: Vec<pins::Seen>,
    /// Compact cross-chunk non-exempt pin tracker: `(pin_number, name, is_active_low)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_pins: Vec<(String, String, bool)>,
    /// How many of the package's terminals the rows written so far number,
    /// as the engine counts them after each edit: once they reach the
    /// package's count, the pin table has ended.
    #[serde(default)]
    pub numbered: u32,
    /// Committed exposed-pad / thermal-tab terminal count observed in pin rows.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ep_terminals: u32,
    /// The attempts on the chunk being read (from 1).
    #[serde(default)]
    pub chunk_attempt: u32,
    /// The pin-table answers this table has taken, retries and rereads
    /// together, held to [`pins::table_bound`].
    #[serde(default)]
    pub table_asks: u32,
    /// Why the table was given up part way (a chunk whose attempts ran
    /// out): the rows written stay, and this goes to the person.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gave_up: String,
    /// The last row written, as the table prints it (`SD_D3 (30)`): the
    /// next chunk is asked for the rows that follow it. Empty at the start.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub after_row: String,
    /// The last row of the chunk being read, which becomes
    /// [`after_row`](Self::after_row) once the chunk is written.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub after_next: String,
    /// Two answers for one row or one number that disagree (another
    /// name): never taken silently, they go to the person.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conflicts: String,
    /// The bundle's role-kind map (`data/maps/role-kinds.json`), once read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_kinds: BTreeMap<String, pins::RoleKind>,
    /// The made component's draft, which the pins are imported onto.
    #[serde(default)]
    pub component_draft: u64,
    /// Rows the rules could not settle, for the vote (legacy inline path;
    /// live runs store unsettled rows by host blob handle in `doubt_batches`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doubt: Vec<pins::Seen>,
    /// Unsettled pin rows kept by host blob handle + pin numbers (O(1) State).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doubt_batches: Vec<pins::DoubtBatch>,
    /// Host blob handle of the chunk currently being voted on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vote_handle: String,
    /// Active vote batch rows currently being voted on (bounded by `VOTE_BATCH_BYTES`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vote_rows: Vec<pins::Seen>,
    /// Accumulated counts and usage across chunked `pin-vote` batches.
    #[serde(default, skip_serializing_if = "pins::VoteProgress::is_empty")]
    pub vote_progress: pins::VoteProgress,
    /// Host blob handles of oversized single-row vote samples read one by one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vote_sample_handles: Vec<String>,
    /// Parsed sample directions for an oversized single-row vote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vote_sample_readings: Vec<pins::SampleReading>,
    /// How many samples vote on them (the policy's `pin-vote` method).
    #[serde(default)]
    pub vote_samples: u32,
    /// Rows the vote did not settle, for the active `pin-check` review card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub split: Vec<pins::Seen>,
    /// What the vote's samples gave each split row on the active card, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub said: Vec<String>,
    /// Remaining split rows awaiting `pin-check` review, kept by host blob handles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub split_batches: Vec<pins::SplitBatch>,
    /// In-flight blob hydration for the next `pin-check` card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_loading: Option<pins::CheckLoading>,
    /// Already-sent peripheral definitions in the working pinout document,
    /// keyed by label -> metadata + per-role FNV-1a hashes so later chunks
    /// union new roles without overwriting earlier ones.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peripherals_sent: BTreeMap<String, pins::PeripheralTrack>,
    /// Peripheral role deltas carried by the chunk currently in-flight (`pin-edit`),
    /// committed into `peripherals_sent` once the chunk finishes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peripherals_pending: Vec<(String, pins::PeripheralTrack)>,
    /// The document's revision after the last call.
    #[serde(default)]
    pub revision: u64,
    /// The pin modes' own state (`modes`).
    #[serde(default)]
    pub modes: modes::Work,
    /// The device modes' own state (`devmodes`).
    #[serde(default)]
    pub devices: devmodes::Work,
    /// The marking step's own state.
    #[serde(default)]
    pub marking: marking::Marking,
    /// The handle of the title and ordering pages' text, which the part
    /// number and the manufacturer are read off.
    #[serde(default)]
    pub name_text: String,
    /// The decision on the card that is open, while it is.
    #[serde(default)]
    pub asking: Option<Decision>,
    /// The part number and the manufacturer, as the person confirmed them.
    #[serde(default)]
    pub mpn: String,
    /// The matched marking/input span consumed when [`Self::mpn`] was resolved
    /// from an ordering table's marking column, so manufacturer extraction
    /// strips the marking from [`Self::part`] instead of offering it as maker.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mpn_source: String,
    #[serde(default)]
    pub manufacturer: String,
    /// The Part's draft, the drafts it is published with and those of
    /// them that cannot publish.
    #[serde(default)]
    pub part_draft: u64,
    #[serde(default)]
    pub publish_with: Vec<u64>,
    /// Unresolved facts on the part and its dependencies, kept across plugin steps.
    #[serde(default)]
    pub ratings: ratings::Ratings,
    #[serde(default)]
    pub blueprint: blueprints::Work,
    #[serde(default)]
    pub review_notes: Vec<ReviewNote>,
    #[serde(default)]
    pub review_findings: Vec<publish::ReviewFinding>,
    #[serde(default)]
    pub review_cursor: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_scan: Option<publish::CheckScan>,
    #[serde(default)]
    pub blocked: Vec<u64>,
    /// What one publish makes: each lineage with the revision it gets.
    #[serde(default)]
    pub publishing: String,
    /// The handle of the review report the host built from the ledger.
    #[serde(default)]
    pub report: String,
    /// The made component's revision its publish made; 0 until published.
    #[serde(default)]
    pub published_revision: u64,
    /// The Part its publish made (id and revision; 0 until published): the
    /// root a library folder is given.
    #[serde(default)]
    pub published_part: [u64; 2],
    /// The writable library folder the part is offered to: its library id
    /// and name, and what publishing there would write.
    #[serde(default)]
    pub folder: [String; 2],
    #[serde(default)]
    pub folder_preview: String,
    /// Where the person's own library is created when they have no folder
    /// that takes writes, and whether this run is creating it (their yes
    /// on the card covers the publish there too).
    #[serde(default)]
    pub personal: String,
    #[serde(default)]
    pub creating: bool,
    /// The library folders the folder card offers (library id and name):
    /// the person's own library first when it exists, then every other
    /// ready folder that takes writes.
    #[serde(default)]
    pub folders: Vec<[String; 2]>,
    /// The folder card's answer, recorded once the write says what it did.
    #[serde(default)]
    pub folder_choice: String,
    /// The part was found published in this project already: the run
    /// makes nothing and offers it to a library folder.
    #[serde(default)]
    pub reused: bool,
    /// The made part's drafts found already, which the person was asked
    /// about (`part/drafts`).
    #[serde(default)]
    pub drafts_kept: Vec<u64>,
    /// The drafts this run's closure added beside them, dropped again if
    /// the person stops.
    #[serde(default)]
    pub drafts_created: Vec<u64>,
    /// The pin-rule stage's own state.
    #[serde(default)]
    pub rules: rules::Rules,
    /// The page the part number is looked for on now: the ordering table's
    /// first, then each after it.
    #[serde(default)]
    pub number_page: u32,
    /// The ordering table as its first page shows it: the shape its rows
    /// share ([`publish::shape`]) and the header line above them, for
    /// following it onto the next pages.
    #[serde(default)]
    pub table_rows: String,
    #[serde(default)]
    pub table_header: Vec<String>,
    /// How the part number is being looked for: following the table (0),
    /// searching the whole document (1), or reading again the page of the
    /// best hit (2).
    #[serde(default)]
    pub number_search: u8,
    /// The whole-document search's best hit so far: its page and rank
    /// ([`publish::rank`]); page 0 for none.
    #[serde(default)]
    pub number_best: [u32; 2],
    /// The maker the model reads off the pages, when the part's name holds
    /// none ([`publish::MakerRead`]).
    #[serde(default)]
    pub maker: publish::MakerRead,
    /// Concise, factual one-line device description extracted from the
    /// datasheet for the drafted manufacturer Part's metadata.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Who submitted values edits / preset fallback (`"person"` or `"agent"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub values_actor: String,
    /// Who chose the publish destination folder (`"person"` or `"agent"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder_actor: String,
    /// Direct custom order code submitted on `pub-number` awaiting strict
    /// verification against the ordering page.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub custom_mpn: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub custom_mpn_actor: String,
    /// Printed 2-terminal polarity or bidirectional evidence backing pin names.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_polarity_evidence: String,
    /// How many times the pin-table page range was revised mid-run (max 2).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub page_revisions: u32,
    /// Ordering-scheme page observed during `pub-read` / `pub-more` (0 if none).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ordering_scheme_page: u32,
    /// Pending composed ordering-scheme submission awaiting verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_scheme: Option<publish::ComposedScheme>,
    /// Stored segment-by-segment derivation provenance for a composed MPN.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mpn_derivation: Vec<publish::SchemeDerivation>,
    /// Explicit datasheet page citing RF module keep-out dimensions (0 = default).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub keepout_page: u32,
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

fn text_map(pairs: &[(&str, String)]) -> String {
    let map: BTreeMap<&str, &str> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    json(&map)
}

fn open(state: &mut State, what: &str, sheet: u32) -> Open {
    let entry = Open {
        id: state.next_id,
        what: what.to_string(),
        sheet,
    };
    state.next_id += 1;
    state.open.push(entry.clone());
    entry
}

/// The pages of the drawing and the ordering table, as the document-text
/// entry reads them (`31, 40`).
/// What the values request is given of the generator: its parameters'
/// keys, labels and types, and the preset's values (shipped or embedded).
const DESCRIBED: [&str; 10] = [
    "/shipped/0/description/params/*/key",
    "/shipped/0/description/params/*/label",
    "/shipped/0/description/params/*/type",
    "/shipped/0/description/params/*/default",
    "/shipped/0/description/presets/*/params",
    "/embedded/0/description/params/*/key",
    "/embedded/0/description/params/*/label",
    "/embedded/0/description/params/*/type",
    "/embedded/0/description/params/*/default",
    "/embedded/0/description/presets/*/params",
];

/// The generator's parameters a drawing states, listed for the values
/// request, which keys are lengths, the preset's own lengths, and the
/// preset's effective text/choice values plus parameter defaults for
/// form-constraint verification.
struct Described {
    list: String,
    lengths: Vec<String>,
    own: BTreeMap<String, i64>,
    preset_params: BTreeMap<String, String>,
    param_defaults: BTreeMap<String, String>,
}

/// With no preset (`preset` false) no preset's values are listed or
/// kept: the first preset the reply carries is not this part's.
fn described(view: &str, preset: bool) -> Result<Described, String> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct View {
        #[serde(rename = "/shipped/0/description/params/*/key", default)]
        keys: Vec<String>,
        #[serde(rename = "/shipped/0/description/params/*/label", default)]
        labels: Vec<String>,
        #[serde(rename = "/shipped/0/description/params/*/type", default)]
        kinds: Vec<lengths::Kind>,
        #[serde(rename = "/shipped/0/description/params/*/default", default)]
        defaults: Vec<lengths::Shown>,
        #[serde(rename = "/shipped/0/description/presets/*/params", default)]
        presets: Vec<BTreeMap<String, lengths::Shown>>,
        #[serde(rename = "/embedded/0/description/params/*/key", default)]
        embedded_keys: Vec<String>,
        #[serde(rename = "/embedded/0/description/params/*/label", default)]
        embedded_labels: Vec<String>,
        #[serde(rename = "/embedded/0/description/params/*/type", default)]
        embedded_kinds: Vec<lengths::Kind>,
        #[serde(rename = "/embedded/0/description/params/*/default", default)]
        embedded_defaults: Vec<lengths::Shown>,
        #[serde(rename = "/embedded/0/description/presets/*/params", default)]
        embedded_presets: Vec<BTreeMap<String, lengths::Shown>>,
    }
    let view: View = crate::decoded(view, "the engine's reply")?;
    let (keys, labels, kinds, defaults, presets) = if view.keys.is_empty() {
        (
            view.embedded_keys,
            view.embedded_labels,
            view.embedded_kinds,
            view.embedded_defaults,
            view.embedded_presets,
        )
    } else {
        (
            view.keys,
            view.labels,
            view.kinds,
            view.defaults,
            view.presets,
        )
    };
    let param_defaults: BTreeMap<String, String> = keys
        .iter()
        .zip(defaults)
        .filter_map(|(k, v)| (!v.0.is_empty()).then(|| (k.clone(), v.0)))
        .collect();
    // The preset asked for is the one with its values.
    let preset = if preset {
        presets.into_iter().next().unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let (list, lengths) = lengths::listed(&keys, &labels, &kinds, &preset);
    // Its lengths, to hold a preset found by the part number to the
    // drawing's values.
    let own = lengths
        .iter()
        .filter_map(|key| {
            let value = preset.get(key)?.0.parse::<i64>().ok()?;
            Some((key.clone(), value))
        })
        .collect();
    let preset_params: BTreeMap<String, String> =
        preset.into_iter().map(|(k, v)| (k, v.0)).collect();
    Ok(Described {
        list,
        lengths,
        own,
        preset_params,
        param_defaults,
    })
}

/// The drawing's and the land pattern's pages, as `assist.document_text`
/// takes them.
fn drawing_pages(pages: &Pages) -> String {
    let mut list: Vec<u32> = [pages.drawing, pages.land_pattern]
        .into_iter()
        .filter(|page| *page > 0)
        .collect();
    list.sort_unstable();
    list.dedup();
    let list: Vec<String> = list.iter().map(u32::to_string).collect();
    list.join(", ")
}

fn pages_to_read(pages: &Pages) -> String {
    let ordering = if pages.has_separate_ordering_doc() {
        0
    } else {
        pages.ordering
    };
    let mut list: Vec<u32> = [pages.drawing, ordering, pages.land_pattern]
        .into_iter()
        .filter(|page| *page > 0)
        .collect();
    list.sort_unstable();
    list.dedup();
    let list: Vec<String> = list.iter().map(u32::to_string).collect();
    list.join(", ")
}

fn generator_decision(state: &State, answer: Option<Answer>, status: Status) -> Decision {
    let near = !state.near.is_empty();
    let from = (state.choice_page as usize).saturating_mul(CHOICES_SHOWN);
    let total = (state.choices_total as usize).max(from.saturating_add(state.choices.len()));
    let left = total.saturating_sub(from + CHOICES_SHOWN);
    let drawing = Candidate {
        value: FROM_DRAWING.into(),
        title: if near {
            "Work the package out from its drawing".into()
        } else {
            "None of these: work the package out from its drawing".into()
        },
        evidence: Vec::new(),
    };
    let custom_candidate = Candidate {
        value: custom_pkg::CUSTOM_CHOICE.into(),
        title: "Build a custom package from the drawing (custom pads, terminals & 3D body)".into(),
        evidence: Vec::new(),
    };
    // With near fits the drawing comes first: it is recommended, since a
    // near preset differs from the drawing by what it misses.
    let mut candidates: Vec<Candidate> = if near {
        vec![drawing.clone()]
    } else {
        Vec::new()
    };
    candidates.extend(
        state
            .choices
            .iter()
            .enumerate()
            .take(CHOICES_SHOWN)
            .map(|(at, choice)| {
                let misses = state.near.get(at).map_or("", String::as_str);
                Candidate {
                    value: choice.value(),
                    title: if near {
                        format!(
                            "{} · preset {}: misses the {misses} read off the drawing",
                            choice.generator, choice.preset
                        )
                    } else {
                        format!("{} · preset {}", choice.generator, choice.preset)
                    },
                    evidence: vec![Evidence {
                        source: Source::Check,
                        reference: "library.match_generators".into(),
                        page: 0,
                        location: choice.preset.clone(),
                        quote: if near {
                            format!("{} (misses: {misses})", state.code)
                        } else {
                            state.code.clone()
                        },
                    }],
                }
            }),
    );
    if left > 0 {
        candidates.push(Candidate {
            value: MORE_CHOICES.into(),
            title: format!(
                "{left} more presets {}: show the next {}",
                if near { "come near" } else { "fit" },
                left.min(CHOICES_SHOWN)
            ),
            evidence: Vec::new(),
        });
    }
    if !near {
        candidates.push(drawing);
    }
    candidates.push(custom_candidate);
    Decision {
        id: "package/generator".into(),
        kind: KIND_GENERATOR.into(),
        question: if near {
            format!(
                "No preset fits the package {} of {}. Work it out from its drawing, or take a preset that misses one value?",
                state.code, state.part
            )
        } else if state.mounting.is_empty() && forms::is_hybrid_mounting_form(&state.form) {
            format!(
                "The drawing's mounting style (surface-mount vs through-hole) was not stated for {} ({}). Confirm a matching preset or build a custom package from the drawing?",
                state.code, state.part
            )
        } else {
            format!(
                "Which generator makes the package {} of {}?",
                state.code, state.part
            )
        },
        candidates,
        answer,
        status,
    }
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
    match entry.what.as_str() {
        "lookup" => call(
            "library.search",
            text_map(&[("query", part_number(&state.part).to_string())]),
            &["/result/results/*/entry/mpn"],
        ),
        // The part found, as a Part published in this project: what a
        // library folder can be given. Every hit is a project Part, so each
        // has its number, lineage and revision.
        "lookup-here" => call(
            "library.search",
            text_map(&[("query", format!("{} src:project kind:part", state.mpn))]),
            &[
                "/result/results/*/entry/mpn",
                "/result/results/*/entry/lineage",
                "/result/results/*/entry/revision",
            ],
        ),
        "outline" => {
            let title = state
                .sheets
                .get(entry.sheet as usize)
                .map(|sheet| sheet.title.clone())
                .unwrap_or_default();
            Request::Call {
                id: entry.id,
                entry: "assist.document_text".into(),
                // `outline` is a flag of the entry, not text.
                params: format!("{{\"document\":{},\"outline\":true}}", json(&title)),
                want: Vec::new(),
                dry_run: false,
            }
        }
        "pages" => Request::Model {
            id: entry.id,
            prompt: "find-pages".into(),
            values: text_map(&[
                ("attempt", state.attempt.to_string()),
                ("note", state.note.clone()),
                ("part", state.part.clone()),
            ]),
            context: state.outlines.clone(),
            schema: "pages".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "read" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", pages_to_read(&state.pages)),
            ]),
            &["/text"],
        ),
        "read-ordering" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.ordering_doc().to_string()),
                ("pages", state.pages.ordering.to_string()),
            ]),
            &["/text"],
        ),
        "package" => Request::Model {
            id: entry.id,
            prompt: "package".into(),
            values: text_map(&[
                ("attempt", state.attempt.to_string()),
                ("note", state.note.clone()),
                ("part", state.part.clone()),
            ]),
            context: vec![state.text.clone()],
            schema: "package".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "verify" => Request::Data {
            id: entry.id,
            file: state.text.clone(),
            want: vec!["/text".into()],
        },
        "params" => Request::Data {
            id: entry.id,
            file: state.values.clone(),
            want: vec!["/params".into(), "/keepout".into()],
        },
        "match" => {
            // What is known of the package: its code, its terminals, its pitch,
            // and its PCB mounting style (surface_mount | through_hole | mixed).
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Known<'a> {
                #[serde(skip_serializing_if = "Option::is_none")]
                package: Option<&'a str>,
                /// With no package code: the part number, whose leading
                /// declared name names the preset.
                #[serde(skip_serializing_if = "Option::is_none")]
                part_number: Option<&'a str>,
                #[serde(skip_serializing_if = "Option::is_none")]
                terminals: Option<u32>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pitch: Option<&'a str>,
                #[serde(skip_serializing_if = "Option::is_none")]
                mounting: Option<&'a str>,
                #[serde(skip_serializing_if = "BTreeMap::is_empty")]
                params: &'a BTreeMap<String, String>,
            }
            call(
                "library.match_generators",
                json(&Known {
                    package: (!state.code_none).then_some(state.code.as_str()),
                    part_number: state.code_none.then_some(part_number(&state.part)),
                    terminals: (state.terminals > 0).then_some(state.terminals),
                    pitch: (!state.pitch.is_empty()).then_some(state.pitch.as_str()),
                    mounting: (!state.mounting.is_empty()).then_some(state.mounting.as_str()),
                    params: &state.form_constraints,
                }),
                &[
                    "/presets/0/why",
                    "/presets/*/fits",
                    "/presets/*/generator",
                    "/presets/*/preset",
                    "/near/*/generator",
                    "/near/*/preset",
                    "/near/*/misses",
                ],
            )
        }
        "match-page" => Request::Data {
            id: entry.id,
            file: state.match_handle.clone(),
            want: vec![
                "/presets/0/why".into(),
                "/presets/*/fits".into(),
                "/presets/*/generator".into(),
                "/presets/*/preset".into(),
                "/near/*/generator".into(),
                "/near/*/preset".into(),
                "/near/*/misses".into(),
            ],
        },
        "describe" => call(
            "library.generators",
            if state.preset.is_empty() {
                text_map(&[("generator", state.generator.clone())])
            } else {
                text_map(&[
                    ("generator", state.generator.clone()),
                    ("preset", state.preset.clone()),
                ])
            },
            &DESCRIBED,
        ),
        // The drawing's and the land pattern's pages only: the values are
        // read off them, not the ordering table.
        "values-pages" => call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", drawing_pages(&state.pages)),
            ]),
            &[],
        ),
        "values" => {
            let params_with_hint = format!(
                "{}{}",
                state.param_list,
                values::module_keepout_prompt_hint(&state.generator)
            );
            Request::Model {
                id: entry.id,
                prompt: "package-values".into(),
                values: text_map(&[
                    ("attempt", state.attempt.to_string()),
                    ("code", state.code.clone()),
                    ("generator", state.generator.clone()),
                    ("note", state.note.clone()),
                    ("params", params_with_hint),
                    ("part", state.part.clone()),
                    ("preset", preset_words(state)),
                ]),
                context: vec![if state.values_text.is_empty() {
                    state.text.clone()
                } else {
                    state.values_text.clone()
                }],
                schema: "package-values".into(),
                tools: Vec::new(),
                samples: 1,
            }
        }
        "make" => make_call(state, entry.id, false),
        "values-check" => make_call(state, entry.id, true),
        "lands" => {
            // What the land pattern states stays with the host too, in the
            // model's answer.
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Held<'a> {
                #[serde(rename = "$ref")]
                handle: &'a str,
                at: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Revision {
                id: u64,
                revision: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Footprint {
                revision: Revision,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Compare<'a> {
                footprint: Footprint,
                stated: Held<'a>,
            }
            call(
                "library.compare_lands",
                json(&Compare {
                    footprint: Footprint {
                        revision: Revision {
                            id: state.footprint_id,
                            revision: state.footprint_revision,
                        },
                    },
                    stated: Held {
                        handle: &state.values,
                        at: "/stated",
                    },
                }),
                &[
                    "/ok",
                    "/rows/*/ok",
                    "/rows/*/words",
                    "/rows/*/what",
                    "/rows/*/built",
                    "/rows/*/stated",
                ],
            )
        }
        "stated" => Request::Data {
            id: entry.id,
            file: state.values.clone(),
            want: vec!["/stated".into()],
        },
        "printed" => {
            // One stated length against the page it is read off.
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Held<'a> {
                #[serde(rename = "$ref")]
                handle: &'a str,
                at: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct OnPage<'a> {
                document: &'a str,
                page: u32,
                unit: &'a str,
                value: Held<'a>,
            }
            let at = STATED
                .get(entry.sheet as usize)
                .map_or("", |stated| stated.1);
            call(
                "library.value_on_page",
                json(&OnPage {
                    document: &state.pages.document,
                    page: stated_page(&state.pages),
                    unit: "mm",
                    value: Held {
                        handle: &state.values,
                        at,
                    },
                }),
                &[
                    "/found",
                    "/page_text",
                    "/words",
                    "/matches/*/words",
                    "/elsewhere",
                ],
            )
        }
        "drawn" | "drawn-outer" => {
            // One length read off the drawing (or land pattern, for land
            // parameters) against its page; `"drawn-outer"` checks the outer
            // pad-to-pad span (`land_span + land_length`, e.g. `Y1`) when a
            // land pattern prints outer span instead of centre-to-centre span.
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct OnPage<'a> {
                document: &'a str,
                page: u32,
                unit: &'a str,
                value: String,
            }
            let (key, nm) = state
                .drawn_check
                .get(entry.sheet as usize)
                .map_or(("", 0), |(k, nm)| (k.as_str(), *nm));
            let check_nm = if entry.what == "drawn-outer" {
                let ll = match state.read_params.get("land_length") {
                    Some(lengths::Param::Whole(v)) => *v,
                    _ => 0,
                };
                nm.saturating_add(ll)
            } else {
                nm
            };
            call(
                "library.value_on_page",
                json(&OnPage {
                    document: &state.pages.document,
                    page: if key.starts_with("keepout_") && state.keepout_page > 0 {
                        state.keepout_page
                    } else {
                        drawn_page(&state.pages, key)
                    },
                    unit: "mm",
                    value: values::mm(check_nm),
                }),
                &[
                    "/found",
                    "/page_text",
                    "/words",
                    "/matches/*/words",
                    "/elsewhere",
                ],
            )
        }
        what if what.starts_with("custom-") => {
            custom_pkg::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        what if what.starts_with("mode-") => {
            modes::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        ENDING => Request::Data {
            id: entry.id,
            file: "ledger:".into(),
            want: vec!["/decisions/*/status".into()],
        },
        what if what.starts_with("dev-") => {
            devmodes::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        what if what.starts_with("mark-") => marking::request(state, what, entry.id, entry.sheet)
            .unwrap_or(Request::Close { id: entry.id }),
        what if what == "rules" || what.starts_with("rule-") => {
            rules::request(state, what, entry.id, entry.sheet)
                .unwrap_or(Request::Close { id: entry.id })
        }
        what if what.starts_with("pin")
            || what.starts_with("drafts-")
            || what == "pages-revise" =>
        {
            pins::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        "form-check" => Request::Data {
            id: entry.id,
            file: forms::FILE.into(),
            want: if state.form.is_empty() {
                vec!["/forms".into()]
            } else {
                vec![
                    format!("/forms/{}", state.form),
                    format!("/preset_forms/{}", state.form),
                ]
            },
        },
        "forms" => Request::Data {
            id: entry.id,
            file: forms::FILE.into(),
            want: vec![format!("/forms/{}", state.form)],
        },
        "values-edit" => values::item(state, entry.id),
        what if what.starts_with("ratings-") => {
            ratings::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        what if what.starts_with("blueprint-") => {
            blueprints::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        what if what.starts_with("pub-") => {
            publish::request(state, what, entry.id).unwrap_or(Request::Close { id: entry.id })
        }
        "values-ask" => Request::Decide {
            id: entry.id,
            decision: values_decision(state, None, Status::Person),
            recommended: if state.preset.is_empty() {
                EDIT_VALUES.into()
            } else {
                PRESET_VALUES.into()
            },
        },
        "differ" => Request::Item {
            id: entry.id,
            layout: LANDS_LAYOUT.into(),
            data: state.differ.clone(),
            waits: Waits::Once,
            place: PLACE_CHAT.into(),
        },
        _ => Request::Decide {
            id: entry.id,
            decision: generator_decision(state, None, Status::Person),
            // When mounting style was omitted on a hybrid SMT/THT/mixed family,
            // leave `recommended` empty so neither interactive nor unattended
            // (`--accept-recommended`) runs can silently choose an unverified preset.
            // Otherwise recommend the drawing for near fits, or the first exact fit.
            recommended: if hybrid_mounting_unconfirmed(state)
                || (!state.choices_named && state.near.is_empty() && state.choices.len() > 1)
            {
                String::new()
            } else if state.near.is_empty() {
                state
                    .choices
                    .first()
                    .map(Choice::value)
                    .unwrap_or_else(|| FROM_DRAWING.into())
            } else {
                FROM_DRAWING.into()
            },
        },
    }
}

/// True when `mounting` was omitted and either the reported package form or
/// any matched candidate generator spans SMT/through-hole/mixed mounting styles.
fn hybrid_mounting_unconfirmed(state: &State) -> bool {
    state.mounting.is_empty()
        && (forms::is_hybrid_mounting_form(&state.form)
            || state
                .choices
                .iter()
                .any(|c| forms::is_hybrid_mounting_generator(&c.generator)))
}

/// The part number: the full trailing digit-bearing span of the part's name
/// (all whitespace tokens from the first digit-bearing token onward, or the
/// last token when none contains a digit), so space-containing codes such as
/// `"BZV55B5V1 L0G"` and `"G5V-1 DC5"` are preserved whole.
fn part_number(part: &str) -> &str {
    let trimmed = part.trim();
    if trimmed.is_empty() {
        return "";
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && trimmed[i..].chars().next().is_some_and(char::is_whitespace) {
            i += trimmed[i..].chars().next().map_or(1, char::len_utf8);
        }
        let start = i;
        while i < bytes.len()
            && trimmed[i..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
        {
            i += trimmed[i..].chars().next().map_or(1, char::len_utf8);
        }
        if trimmed[start..i].bytes().any(|b| b.is_ascii_digit()) {
            return &trimmed[start..];
        }
    }
    trimmed.split_whitespace().last().unwrap_or_default()
}

/// Whether a pin-table row denotes an exposed thermal pad / tab terminal.
pub(crate) fn is_ep_pin_row(row: &pins::Seen) -> bool {
    let is_ep_token = |s: &str| {
        let low = s.trim().to_ascii_lowercase();
        matches!(
            low.as_str(),
            "ep" | "epad"
                | "exp"
                | "dap"
                | "pad"
                | "tab"
                | "thermal"
                | "thermal_pad"
                | "exposed_pad"
                | "gnd_ep"
                | "ep_gnd"
                | "slug"
                | "0"
        ) || (low.starts_with("ep")
            && low.len() > 2
            && low[2..].bytes().all(|b| b.is_ascii_digit() || b == b'_'))
    };
    let mentions_ep = |s: &str| {
        let low = s.trim().to_ascii_lowercase();
        is_ep_token(&low)
            || low.contains("exposed pad")
            || low.contains("thermal pad")
            || low.contains("die attach")
            || low.contains("center pad")
            || low.contains("heat sink")
            || low.contains("heatsink")
            || low.contains("epad")
    };
    is_ep_token(&row.number) || mentions_ep(&row.name) || row.labels.iter().any(|l| mentions_ep(l))
}

fn ask(state: &mut State, what: &str, phase: Phase) -> Vec<Request> {
    state.phase = phase;
    let entry = open(state, what, 0);
    vec![request_for(state, &entry)]
}

fn end(
    state: &mut State,
    phase: Phase,
    outcome: Outcome,
    summary: String,
    result: String,
) -> Vec<Request> {
    state.phase = phase;
    state.open.clear();
    vec![Request::Done {
        outcome,
        summary,
        result,
    }]
}

/// The stages after the pins, in their order (`docs/design/decision-engine.md`
/// §7.1 steps 2 and 3): the pin modes, the pin-mode rule script, the
/// marking, publishing. Each starts from [`next`] and hands on to it when
/// it is done; whether a stage runs on pins that were not applied is its
/// own call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Modes,
    Devices,
    Rules,
    Marking,
    Publish,
}

/// The stages in their order.
const STAGES: [Stage; 5] = [
    Stage::Modes,
    Stage::Devices,
    Stage::Rules,
    Stage::Marking,
    Stage::Publish,
];

/// The stages' names in the result's `stages`, in the flow's order.
pub const STAGE_PACKAGE: &str = "package";
pub const STAGE_PINS: &str = "pins";

impl Stage {
    /// Its name in the result's `stages`.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Modes => "defaults",
            Stage::Devices => "modes",
            Stage::Rules => "rules",
            Stage::Marking => "marking",
            Stage::Publish => "publish",
        }
    }
}

/// A stage's status: all it decided is written and settled.
pub const STATUS_DONE: &str = "done";
/// It ran, and left questions open or something unwritten.
pub const STATUS_OPEN: &str = "open";
/// It was skipped, with why: an earlier stage did not give it what it
/// needs. Nothing failed.
pub const STATUS_NOT_REACHED: &str = "not_reached";
/// The stage itself could not do its work.
pub const STATUS_FAILED: &str = "failed";

/// Most bytes of a stage's reason.
pub const REASON_BYTES: usize = 160;
/// Most bytes of the part's name in the summary sentence, which leaves
/// room in [`limits::NAME_BYTES`] for the rest of it.
const SUMMARY_PART_BYTES: usize = 160;

/// One stage's outcome in the result's `stages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct StageReport {
    pub stage: String,
    pub status: String,
    /// One line, at most [`REASON_BYTES`].
    pub reason: String,
}

/// Report `stage`'s outcome: replaces an earlier report of it, else
/// follows the others.
pub fn report(state: &mut State, stage: &str, status: &str, reason: &str) {
    let made = StageReport {
        stage: stage.into(),
        status: status.into(),
        reason: cut_to(reason.trim(), REASON_BYTES),
    };
    match state.stages.iter_mut().find(|s| s.stage == stage) {
        Some(held) => *held = made,
        None => state.stages.push(made),
    }
}

/// `text` cut to at most `max` bytes on a character boundary, with an
/// ellipsis where it was cut.
pub(crate) fn cut_to(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.into();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Sanitize an optional factual 1-line device description extracted from the
/// datasheet: reject non-whitespace control characters, collapse inline
/// whitespace, and bound cleanly to 240 bytes.
pub(crate) fn clean_description(raw: &str) -> Option<String> {
    if raw
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return None;
    }
    let mut collapsed = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.is_empty() {
        return None;
    }
    Some(cut_to(&collapsed, 240))
}

/// The run's one-sentence summary at its end: what became of the part,
/// how many questions it left open (`open`, as the ledger holds them;
/// `more` when the ledger's view was cut, so there are at least that
/// many), and which stages remain open (`STATUS_OPEN`, e.g. `marking`).
/// Each stage's own outcome is also in the result's `stages`.
pub fn summary_line(state: &State, outcome: Outcome, open: usize, more: bool) -> String {
    let has_part = outcome == Outcome::Made || state.part_draft > 0 || state.published_part[0] > 0;
    let (prefix, mid_suffix) = match outcome {
        Outcome::Made => ("Made and published ", String::new()),
        _ if has_part => ("Made ", ", not published".into()),
        _ => {
            let stopped = state
                .stages
                .iter()
                .rev()
                .find(|s| s.status != STATUS_DONE)
                .map(|s| s.stage.as_str());
            match stopped {
                Some(stage) => (
                    "Incomplete for ",
                    format!(": stopped at {stage} (0 Parts created)"),
                ),
                None => ("Incomplete for ", ": 0 Parts created, not published".into()),
            }
        }
    };
    let open_stages: Vec<&str> = state
        .stages
        .iter()
        .filter(|s| s.status == STATUS_OPEN)
        .map(|s| s.stage.as_str())
        .collect();
    let stage_suffix = if open_stages.is_empty() {
        String::new()
    } else {
        format!(" ({})", open_stages.join(", "))
    };
    let tail = match (open, more) {
        (0, false) if has_part && !open_stages.is_empty() => {
            format!("; {} open.", open_stages.join(", "))
        }
        (0, false) => ".".into(),
        (1, false) => format!("; 1 question open{stage_suffix}."),
        (n, false) => format!("; {n} questions open{stage_suffix}."),
        (n, true) => format!("; at least {n} questions open{stage_suffix}."),
    };
    let reserved = prefix.len() + mid_suffix.len() + tail.len();
    let part_budget = limits::NAME_BYTES
        .saturating_sub(reserved)
        .min(SUMMARY_PART_BYTES);
    let part = cut_to(&state.part, part_budget);
    let line = format!("{prefix}{part}{mid_suffix}{tail}");
    cut_to(&line, limits::NAME_BYTES)
}

/// The run's end as a stage gave it, held while the ledger is read for
/// the questions left open ([`ENDING`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Ending {
    pub made: bool,
    pub result: String,
}

/// The ledger read before a run that made the part ends: the questions
/// open are counted from the decisions it holds, so the state keeps none
/// of them.
const ENDING: &str = "run-open";

/// The open-question count from the ledger's statuses, then the end.
fn ended(state: &mut State, view: &str, cut: bool) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Statuses {
        #[serde(rename = "/decisions/*/status", default)]
        status: Vec<Status>,
    }
    // A ledger that does not read is not "no questions open".
    let read: Statuses = decode!(state, view, "the ledger");
    let open = read.status.iter().filter(|s| **s == Status::Open).count();
    let Some(ending) = state.ending.take() else {
        return Vec::new();
    };
    let outcome = if ending.made {
        Outcome::Made
    } else {
        Outcome::Partial
    };
    state.counted = true;
    let summary = summary_line(state, outcome, open, cut);
    end(state, Phase::Done, outcome, summary, ending.result)
}

/// After the pins (`after` is `None`) or after the stage `after`: start
/// the next stage this plugin has, else end the run ([`done`]).
pub fn next(state: &mut State, after: Option<Stage>) -> Vec<Request> {
    let from = after
        .and_then(|done| STAGES.iter().position(|s| *s == done))
        .map_or(0, |at| at + 1);
    // A stage that has ended keeps none of its chunk: what it read of the
    // pins (names, functions) and of the model leaves the state, since no
    // later stage reads it (the rules from the device modes are made and
    // applied within that stage).
    let past = |stage: Stage| {
        STAGES
            .iter()
            .position(|s| *s == stage)
            .is_some_and(|at| from > at)
    };
    if past(Stage::Modes) {
        state.modes.pins.clear();
    }
    if past(Stage::Devices) {
        state.devices.pins.clear();
        state.devices.modes.clear();
    }
    if past(Stage::Rules) {
        state.rules.pins.clear();
        state.rules.rules.clear();
        state.rules.templates.clear();
    }
    for stage in STAGES.iter().skip(from) {
        match stage {
            Stage::Modes => return modes::start(state),
            Stage::Devices => return devmodes::start(state),
            Stage::Rules => return rules::start(state),
            Stage::Marking => return marking::start(state),
            // A part is published with its pins applied; else it ends
            // made and unpublished.
            Stage::Publish if state.pins == "applied" => return blueprints::start(state),
            // Not for these pins: on to the one after.
            Stage::Publish => {}
        }
    }
    done(state)
}

/// The path the package took, as the result names it: made by a preset's
/// generator, by a family from its drawing with no preset, or ground-up as a
/// custom package.
pub fn package_path(state: &State) -> &'static str {
    if state.custom.active {
        custom_pkg::PATH_CUSTOM
    } else if state.family.is_some() {
        PATH_FROM_DRAWING
    } else {
        "generator"
    }
}

/// End the run with its result, each stage's outcome in it. Partial
/// until publishing exists, which decides whether the part is made; the
/// summary sentence is written in one place, as the run ends ([`step`]).
pub fn done(state: &mut State) -> Vec<Request> {
    let summary = String::new();
    let (generator, preset) = (state.generator.clone(), state.preset.clone());
    let result = result(state, package_path(state), &generator, &preset);
    end(state, Phase::Done, Outcome::Partial, summary, result)
}

fn finished(state: &State) -> bool {
    matches!(state.phase, Phase::Done | Phase::Cancelled | Phase::Failed)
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

fn decision(id: &str, kind: &str, question: String, answer: Answer, status: Status) -> Decision {
    Decision {
        id: id.into(),
        kind: kind.into(),
        question,
        candidates: Vec::new(),
        answer: Some(answer),
        status,
    }
}

/// Whether `number` stands in `text` as a word of its own, whatever the
/// case: `TPS22990DMLR` in `Texas Instruments TPS22990DMLR`.
fn names(text: &str, number: &str) -> bool {
    let split = |text: &str| -> Vec<String> {
        text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    // A part number may have spaces of its own (`NWX 7731A`): its words
    // stand in the text one after another.
    let (words, number) = (split(text), split(number));
    !number.is_empty() && words.windows(number.len()).any(|w| w == number.as_slice())
}

/// Whether `code` is written in `text`, whatever the case and the white
/// space: a page's text may break a line anywhere.
fn written(text: &str, code: &str) -> bool {
    let plain = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let code = plain(code);
    !code.is_empty() && plain(text).contains(&code)
}

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// Minimum non-marker characters on a cited drawing page before a vision-capable
/// host treats an unprinted package code as picture-only (`Status::Unverified`)
/// rather than hard-failing.
pub(crate) const SPARSE_PAGE_CHARS: usize = 300;

/// Non-whitespace characters in `text` outside `=== page N ===` markers.
pub(crate) fn non_marker_chars(text: &str) -> usize {
    text.lines()
        .filter(|line| !line.starts_with("=== page "))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .count()
}

/// Whether pages' text has enough writing to search: a page that is a
/// drawing or a scan reads as its heading line and little else, and says
/// nothing about what is drawn on it.
pub(crate) fn searchable(text: &str) -> bool {
    non_marker_chars(text) >= 40
}

/// The run's result, as the bench and the result item read it.
fn result(state: &State, path: &str, generator: &str, preset: &str) -> String {
    // The fields in name order: the result is canonical JSON text.
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Shown<'a> {
        code: &'a str,
        /// The made component's lineage: what a parent run places as that
        /// part, at `revision`.
        component: u64,
        generator: &'a str,
        lands: &'a str,
        /// The marking ([`marking::Marking::status`]): `marked`, `unmarked`, or empty before.
        marking: &'a str,
        /// Its part number, as the person confirmed it; empty before.
        mpn: &'a str,
        /// Why a package was not made from its drawing
        /// (`unsupported_package_form` or `unread_drawing`); empty otherwise.
        #[serde(skip_serializing_if = "str::is_empty")]
        package_diagnostic: &'a str,
        pages: &'a Pages,
        path: &'a str,
        /// The pins ([`State::pins`]): `applied` to the made part's draft, `read` and not applied, `unread`, or empty before.
        pins: &'a str,
        preset: &'a str,
        published: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        reference_blueprint: Option<&'a blueprints::Blueprint>,
        #[serde(skip_serializing_if = "<[publish::ReviewFinding]>::is_empty")]
        review_findings: &'a [publish::ReviewFinding],
        #[serde(skip_serializing_if = "<[ReviewNote]>::is_empty")]
        review_notes: &'a [ReviewNote],
        /// The component's revision its publish made; 0 until published.
        revision: u64,
        /// Each stage's outcome after the package ([`report`]).
        stages: &'a [StageReport],
        /// The stated lengths against their page ([`State::on_page`]).
        stated: &'a str,
        terminals: u32,
    }
    json(&Shown {
        code: &state.code,
        component: state.root_id,
        generator,
        lands: &state.lands,
        marking: &state.marking.status,
        mpn: &state.mpn,
        package_diagnostic: &state.form_diagnostic,
        pages: &state.pages,
        path,
        pins: &state.pins,
        preset,
        published: state.published_revision > 0,
        review_findings: &state.review_findings,
        reference_blueprint: state.blueprint.result(),
        review_notes: &state.review_notes,
        revision: state.published_revision,
        stages: &state.stages,
        stated: &state.on_page,
        terminals: state.terminals,
    })
}

/// The generator is decided (`choice` is a candidate's value, a
/// `generator/preset` or [`FROM_DRAWING`]): record it, and go on to the
/// generator's values, or end where the package must be worked out from
/// the drawing.
fn decided(
    state: &mut State,
    choice: &str,
    by: &str,
    why: String,
    confidence: Confidence,
) -> Vec<Request> {
    // A preset found by the part number alone stays unverified until the
    // drawing's values are held to it ([`held_to_drawing`]).
    let status = if state.code_none && by.starts_with("check:") && choice != FROM_DRAWING {
        Status::Unverified
    } else {
        Status::Settled
    };
    let settled = generator_decision(
        state,
        Some(answer(choice, by, why, Vec::new(), confidence)),
        status,
    );
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    let taken = state
        .choices
        .iter()
        .find(|offered| offered.value() == choice)
        .cloned();
    state.choices.clear();
    state.near.clear();
    state.choices_total = 0;
    state.match_handle.clear();
    if choice == custom_pkg::CUSTOM_CHOICE {
        if state.drawing_read && !forms::is_unread_form(&state.form) {
            requests.extend(custom_pkg::start(state));
        } else {
            requests.extend(unmade_from_drawing(
                state,
                forms::UnmadeReason::UnreadDrawing,
            ));
        }
        return requests;
    }
    match taken {
        // The generator as a tool: its parameters first, then the values
        // the drawing states.
        Some(taken) => {
            state.form_generators = None;
            state.generator = taken.generator;
            state.preset = taken.preset;
            requests.extend(ask(state, "describe", Phase::Describing));
        }
        // The package goes to its drawing: check whether a parametric family in
        // `forms.json` makes its form; otherwise, if the drawing was read
        // cleanly, enter ground-up custom package authoring. Unread drawings
        // still fail closed without retrying extraction.
        None if !state.form.is_empty()
            && state
                .form_generators
                .as_deref()
                .is_none_or(|allowed| !allowed.is_empty()) =>
        {
            requests.extend(ask(state, "forms", Phase::Describing));
        }
        None if state.drawing_read && !forms::is_unread_form(&state.form) => {
            requests.extend(custom_pkg::start(state));
        }
        None => {
            let reason = forms::diagnose_unmade(&state.form, state.drawing_read);
            requests.extend(unmade_from_drawing(state, reason));
        }
    }
    requests
}

/// Begin preset matching, loading the package form's compatible generator
/// allow-list from `data/maps/forms.json` first whenever a form was reported
/// so incompatible lead forms are never offered or recommended.
fn start_matching(state: &mut State) -> Vec<Request> {
    if state.custom_requested && state.drawing_read && !forms::is_unread_form(&state.form) {
        return decided(
            state,
            custom_pkg::CUSTOM_CHOICE,
            "model",
            "The mechanical drawing requires custom package geometry beyond shipped generators."
                .into(),
            Confidence::Medium,
        );
    }
    if !state.form.is_empty()
        && (forms::is_unread_form(&state.form) || forms::is_generic_unsupported(&state.form))
    {
        state.form_generators = Some(Vec::new());
        state.form_constraints.clear();
        ask(state, "match", Phase::Matching)
    } else {
        ask(state, "form-check", Phase::Matching)
    }
}

/// What the land pattern states, in nanometres, by the operand names of
/// `data/maps/forms.json` (`pitch`, `row_span`, `pad_width`, `pad_length`,
/// `ep_width`, `ep_length`), from the `stated` view of the values answer.
/// The model gives millimetres as printed.
fn stated_numbers(view: &str) -> Result<BTreeMap<String, i64>, String> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Value {
        #[serde(default)]
        value: Option<lengths::Shown>,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Size {
        #[serde(default)]
        width: Option<lengths::Shown>,
        #[serde(default)]
        length: Option<lengths::Shown>,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Stated {
        #[serde(default)]
        pitch: Option<Value>,
        #[serde(default)]
        row_span: Option<Value>,
        #[serde(default)]
        pad: Option<Size>,
        #[serde(default)]
        exposed_pad: Option<Size>,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct View {
        #[serde(rename = "/stated", default)]
        stated: Option<Stated>,
    }
    let stated = crate::decoded::<View>(view, "the engine's reply")?
        .stated
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    let mut put = |name: &str, shown: Option<&lengths::Shown>| {
        if let Some(nm) = shown.and_then(|s| lengths::length_nm(&s.0)) {
            out.insert(name.to_string(), nm);
        }
    };
    put(
        "pitch",
        stated.pitch.as_ref().and_then(|v| v.value.as_ref()),
    );
    put(
        "row_span",
        stated.row_span.as_ref().and_then(|v| v.value.as_ref()),
    );
    put(
        "pad_width",
        stated.pad.as_ref().and_then(|s| s.width.as_ref()),
    );
    put(
        "pad_length",
        stated.pad.as_ref().and_then(|s| s.length.as_ref()),
    );
    put(
        "ep_width",
        stated.exposed_pad.as_ref().and_then(|s| s.width.as_ref()),
    );
    put(
        "ep_length",
        stated.exposed_pad.as_ref().and_then(|s| s.length.as_ref()),
    );
    Ok(out)
}

/// A package no preset makes: the land pattern the datasheet prints as
/// the family's own land parameters (`data/maps/forms.json`), added to the
/// values read; where it prints none, or not every value a land parameter
/// needs, the lands are the generator's estimate, and why is kept for the
/// values' decision.
fn from_land_pattern(state: &mut State, stated: &BTreeMap<String, i64>) {
    let Some(family) = state.family.clone() else {
        return;
    };
    match forms::lands(&family, stated, &state.read_params) {
        Ok(lands) if !lands.is_empty() => {
            state.read_params.extend(lands);
            if !state.asked_params.is_empty() {
                state.asked_params = codec::hex(&codec::sha256(
                    json(&lengths::Bare(&state.read_params)).as_bytes(),
                ));
            }
            state.lands_basis = "printed".into();
            state.lands_why.clear();
        }
        Ok(_) => {
            state.lands_basis = "estimate".into();
            state.lands_why = format!(
                "the generator {} takes no land pattern as parameters",
                family.generator
            );
        }
        Err(_) if stated.is_empty() => {
            state.lands_basis = "estimate".into();
            state.lands_why = "the datasheet prints no land pattern that was read".into();
        }
        Err(absent) => {
            state.lands_basis = "estimate".into();
            state.lands_why = pins::cut(format!(
                "the land pattern read does not give {}",
                absent.join(", ")
            ));
        }
    }
}

/// Where the lands of a package no preset makes come from, in words.
fn lands_words(state: &State) -> String {
    if state.lands_basis == "printed" {
        "its lands are the land pattern the datasheet prints".into()
    } else {
        let why = if state.lands_why.is_empty() {
            "the datasheet prints no land pattern that was read"
        } else {
            state.lands_why.as_str()
        };
        format!(
            "{why}, so its lands are the generator's estimate (the project's land rules of thumb, not a source), unverified"
        )
    }
}

/// The preset as the values request names it; with none, what that asks
/// of the model: every value from the drawing, the family's required ones
/// above all.
fn preset_words(state: &State) -> String {
    match &state.family {
        Some(family) if state.preset.is_empty() => format!(
            "none: no preset makes this package, so no preset's value holds; give every value the drawing states, and these above all: {}",
            family.required.join(", ")
        ),
        _ => state.preset.clone(),
    }
}

/// The family decision of a package no preset makes (`package/family`).
fn family_decision(state: &State, answer: Option<Answer>, status: Status) -> Decision {
    Decision {
        id: "package/family".into(),
        kind: KIND_GENERATOR.into(),
        question: format!(
            "No preset makes the package {} of {}: which generator family makes its form?",
            state.code, state.part
        ),
        candidates: Vec::new(),
        answer,
        status,
    }
}

/// No family makes the package from its drawing: the question stays open
/// in the ledger, the distinct diagnostic (`unsupported_package_form` vs
/// `unread_drawing`) is recorded, and the run ends cleanly without retrying
/// extraction.
fn unmade_from_drawing(state: &mut State, reason: forms::UnmadeReason) -> Vec<Request> {
    state.form_diagnostic = reason.code().into();
    let why = reason.message();
    let summary = cut_to(
        &format!(
            "{}: no preset makes the package {}, and it was not made from its drawing: {why}.",
            state.part, state.code
        ),
        limits::NAME_BYTES,
    );
    let mut requests = vec![Request::Record {
        decisions: vec![family_decision(state, None, Status::Open)],
    }];
    let result = result(state, PATH_FROM_DRAWING, FROM_DRAWING, "");
    requests.extend(end(state, Phase::Done, Outcome::Partial, summary, result));
    requests
}

/// The page the land pattern's values are read off: the land pattern's,
/// or the drawing's where the datasheet has no land pattern page.
fn stated_page(pages: &Pages) -> u32 {
    if pages.land_pattern > 0 {
        pages.land_pattern
    } else {
        pages.drawing
    }
}

/// Whether a generator length parameter is a land-pattern dimension printed on
/// the land-pattern page when separate from the package drawing.
fn is_land_param(key: &str) -> bool {
    key.starts_with("land_")
        || key.starts_with("keepout_")
        || matches!(
            key,
            "ep_width"
                | "ep_length"
                | "pad_clearance"
                | "mask_web"
                | "thermal_via_pitch"
                | "thermal_via_drill"
                | "thermal_via_pad"
        )
}

/// Whether a generator parameter is a PCB board/design-rule setting rather
/// than a dimension printed on a component datasheet (e.g. `board_mask_expansion_nm`).
fn is_non_datasheet_param(key: &str) -> bool {
    key.starts_with("board_")
}

/// Whether `overall_height_max` equals `body_height_max + standoff_max`
/// (within 1 µm) using two dimensions already verified against the drawing.
fn is_derived_overall_height_max(state: &State, nm: i64) -> bool {
    let body_max = match state.read_params.get("body_height_max") {
        Some(lengths::Param::Whole(v)) if *v > 0 => Some(*v),
        _ => state
            .drawn_bounds
            .get("body_height")
            .map(|b| b[1])
            .or_else(|| match state.read_params.get("body_height") {
                Some(lengths::Param::Whole(v)) if *v > 0 => Some(*v),
                _ => None,
            }),
    };
    let standoff_max = state
        .drawn_bounds
        .get("standoff")
        .map(|b| b[1])
        .or_else(|| match state.read_params.get("standoff") {
            Some(lengths::Param::Whole(v)) if *v > 0 => Some(*v),
            _ => None,
        });
    matches!((body_max, standoff_max), (Some(bh), Some(so)) if (nm - (bh + so)).abs() <= 1_000)
}

/// The datasheet page to verify a drawn length parameter against.
fn drawn_page(pages: &Pages, key: &str) -> u32 {
    if is_land_param(key) {
        stated_page(pages)
    } else {
        pages.drawing
    }
}

/// The values are read and the page has been asked about each stated
/// length: make the part, or compare the made lands again when the
/// generator's parameters are those the part was made with.
fn make_or_compare(state: &mut State) -> Vec<Request> {
    let same = state.footprint_id != 0
        && !state.asked_params.is_empty()
        && state.asked_params == state.made_params;
    if same {
        ask(state, "lands", Phase::Comparing)
    } else {
        ask(state, "make", Phase::Making)
    }
}

/// The text at `at` of a column of a view, empty when the column is short.
fn nth(list: &[String], at: usize) -> &str {
    list.get(at).map_or("", String::as_str)
}

/// A name a person reads for what `library.compare_lands` compared.
fn land_title(what: &str) -> &str {
    match what {
        "pad" => "Land size",
        "pitch" => "Pitch",
        "row_span" => "Row span",
        "exposed_pad" => "Exposed pad",
        "count" => "Lands",
        other => other,
    }
}

/// One compared value of the lands: what it is, what the footprint has,
/// what the land pattern states, and whether they agree.
struct Compared<'a> {
    what: &'a str,
    built: &'a str,
    stated: &'a str,
    ok: bool,
}

/// The data of the item that shows the difference (layout
/// [`LANDS_LAYOUT`]): every compared value, the land pattern's page
/// beside the first that differs, and the decision the item answers.
fn differ_data(state: &State, rows: &[Compared<'_>]) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Row<'a> {
        made: &'a str,
        state: &'a str,
        stated: &'a str,
        what: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Differ<'a> {
        decision: &'a str,
        /// The generated footprint, drawn beside the drawing's page.
        footprint: String,
        rows: Vec<Row<'a>>,
        source: Evidence,
        stated: &'a str,
        summary: String,
        title: &'a str,
    }
    let differing = rows.iter().filter(|row| !row.ok).count();
    let first = rows.iter().find(|row| !row.ok);
    let stated = first.map_or("", |row| row.stated);
    let page = stated_page(&state.pages);
    // The page's own words around the value, where the page prints it.
    let quote = first
        .and_then(|row| state.printed.get(row.what))
        .map_or(stated, String::as_str);
    json(&Differ {
        decision: "package/lands",
        footprint: format!(
            "footprint:{}@{}",
            state.footprint_id, state.footprint_revision
        ),
        rows: rows
            .iter()
            .map(|row| Row {
                made: row.built,
                state: if row.ok { "ok" } else { "check" },
                stated: row.stated,
                what: land_title(row.what),
            })
            .collect(),
        source: Evidence {
            source: Source::Document,
            reference: state.pages.document.clone(),
            page,
            location: first.map_or("", |row| land_title(row.what)).into(),
            quote: quote.into(),
        },
        stated,
        summary: format!(
            "{differing} of {} values read off the land pattern differ from the lands the generator made.",
            rows.len()
        ),
        title: "Lands against the drawing",
    })
}

/// The person's or agent's choice between the drawing's values and the made lands.
fn lands_decision(state: &State, choice: &str, actor: &str) -> Decision {
    let by = respondent(actor);
    let differs = |title: &str, value: &str| Candidate {
        value: value.into(),
        title: title.into(),
        evidence: vec![Evidence {
            source: Source::Check,
            reference: "library.compare_lands".into(),
            page: 0,
            location: String::new(),
            quote: state.note.clone(),
        }],
    };
    Decision {
        id: "package/lands".into(),
        kind: KIND_LANDS.into(),
        question: format!(
            "The lands the generator made for {} differ from what was read off the drawing. Which stand?",
            state.part
        ),
        candidates: vec![
            differs("The drawing's values", APPLY),
            differs("The generated lands", KEEP),
        ],
        answer: Some(answer(
            choice,
            by,
            format!("Chosen by {}.", actor_phrase(by)),
            Vec::new(),
            Confidence::High,
        )),
        status: Status::Settled,
    }
}

/// The package is made and its lands are judged: record the values'
/// decision and end this version's run (the pins are the flow's next
/// steps).
fn made(state: &mut State, lands: &str, ok: bool, note: &str) -> Vec<Request> {
    state.lands = lands.to_string();
    // What the page says of the stated lengths: a page without text
    // leaves them unverified, which is not the same as wrong.
    let (printed, on_page) = match state.on_page.as_str() {
        _ if state.values.is_empty() => (false, "no values were read off the page".into()),
        "found" => (true, String::new()),
        // No length stated bears nothing out: unverified, not checked.
        "none" | "" => (false, "the answer states no length".into()),
        "missing" => (false, state.not_printed.join("; ")),
        _ => (false, state.unchecked.join("; ")),
    };
    let lands_ok = ok;
    // With no preset, lands that are the generator's estimate stay
    // unverified, whatever else the page bears out.
    let estimate = state.family.is_some() && state.lands_basis != "printed";
    let ok = lands_ok && printed && !estimate;
    let settled = decision(
        "package/values",
        KIND_VALUES,
        format!(
            "Which values does the drawing state for the package {} of {}?",
            state.code, state.part
        ),
        answer(
            &state.values,
            if state.preset_only || !state.person_params.is_empty() {
                respondent(&state.values_actor)
            } else {
                "model"
            },
            if !state.person_params.is_empty() {
                let who = if is_agent(&state.values_actor) {
                    "The agent"
                } else {
                    "The person"
                };
                pins::cut(format!(
                    "{who} gave the values. {} {}",
                    values_trouble(state),
                    state.note
                ))
            } else if state.preset_only {
                let who = if is_agent(&state.values_actor) {
                    "The agent"
                } else {
                    "The person"
                };
                pins::cut(format!(
                    "{who} chose the preset {}'s own values. {} {}",
                    state.preset,
                    values_trouble(state),
                    state.note
                ))
            } else {
                format!(
                    "Read off pages {}; made by the generator {}.",
                    pages_to_read(&state.pages),
                    state.generator
                )
            },
            {
                let mut checks = vec![
                    verified("generator-accepts", true, ""),
                    verified("stated-on-page", printed, &on_page),
                    verified("lands-match-drawing", lands_ok, note),
                ];
                // No preset: whether the lands are the printed land pattern
                // or the generator's estimate, said plainly.
                if state.family.is_some() {
                    checks.push(verified(
                        "lands-from-land-pattern",
                        state.lands_basis == "printed",
                        &lands_words(state),
                    ));
                }
                checks
            },
            if ok {
                Confidence::High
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
    let summary = if state.family.is_some() && state.lands_basis != "printed" {
        format!(
            "{}: the package {} was made by the generator {} with no preset, from the drawing's values; {}.",
            state.part,
            state.code,
            state.generator,
            lands_words(state)
        )
    } else if ok {
        format!(
            "{}: the package {} was made by the generator {}, and its lands are what the drawing states.",
            state.part, state.code, state.generator
        )
    } else if lands_ok {
        format!(
            "{}: the package {} was made by the generator {}, and its lands are what was read off the drawing; the page does not bear those values out ({on_page}).",
            state.part, state.code, state.generator
        )
    } else if lands == "kept" {
        format!(
            "{}: the package {} was made by the generator {}; its lands differ from what was read off the drawing ({note}) and were kept as generated.",
            state.part, state.code, state.generator
        )
    } else {
        format!(
            "{}: the package {} was made by the generator {}; its lands are not borne out by the drawing ({note}).",
            state.part, state.code, state.generator
        )
    };
    // The package stands: on to its pins.
    report(
        state,
        STAGE_PACKAGE,
        if ok { STATUS_DONE } else { STATUS_OPEN },
        &summary,
    );
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(pins::start(state));
    requests
}

/// The model's answer was refused: ask again with the reason while the
/// policy allows, else end with what is decided so far.
/// A reply that does not read ends the run as failed, naming the codec's
/// words: never taken as an empty reply.
pub(crate) fn unreadable(state: &mut State, why: String) -> Vec<Request> {
    let stage = stage_of(state.phase);
    failed(state, stage, &why)
}

/// The stage a phase belongs to, whose line a failure's reason goes on.
fn stage_of(phase: Phase) -> &'static str {
    match phase {
        Phase::PinText
        | Phase::Pins
        | Phase::PinCite
        | Phase::PinEdit
        | Phase::PinCount
        | Phase::PinPreview
        | Phase::PinVote
        | Phase::PinCheck
        | Phase::PinFix
        | Phase::PinApply => STAGE_PINS,
        Phase::Modes => Stage::Modes.name(),
        Phase::Devices => Stage::Devices.name(),
        Phase::Rules => Stage::Rules.name(),
        Phase::Marking => Stage::Marking.name(),
        Phase::PartNumber
        | Phase::Manufacturer
        | Phase::PartDraft
        | Phase::Checks
        | Phase::Review
        | Phase::Publish => Stage::Publish.name(),
        _ => STAGE_PACKAGE,
    }
}

/// End failed. The reason, which may be a refusal's, the codec's or the
/// model's words, goes on `stage`'s line, which is text. The summary is a
/// name (at most [`limits::NAME_BYTES`]): fixed words and the part's name
/// only, never outside text.
pub(crate) fn failed(state: &mut State, stage: &str, why: &str) -> Vec<Request> {
    report(state, stage, STATUS_FAILED, why);
    let summary = cut_to(
        &format!(
            "{}: the {stage} stage failed; its line says why.",
            state.part
        ),
        limits::NAME_BYTES,
    );
    let result = result(state, "", "", "");
    end(state, Phase::Failed, Outcome::Failed, summary, result)
}

fn refused(state: &mut State, what: &str, phase: Phase, limit: u32, why: String) -> Vec<Request> {
    state.note = why.clone();
    if state.attempt < limit {
        state.attempt += 1;
        ask(state, what, phase)
    } else {
        failed(state, STAGE_PACKAGE, &why)
    }
}

/// The values were refused (by the generator, or no answer fit): back to
/// the model while attempts remain. Then, with the `ask` policy, the
/// person decides; never a failed run while the person can still answer.
fn values_refused(state: &mut State, why: String) -> Vec<Request> {
    state.drawn_check.clear();
    state.drawn_bounds.clear();
    // The person's own values: the generator's words go back to them.
    if !state.person_params.is_empty() {
        return values::checked(state, Some(&why));
    }
    let limit = state.attempts_values;
    if state.attempt >= limit && state.ask_lands && !state.preset_only {
        state.note = why;
        return ask(state, "values-ask", Phase::Asking);
    }
    refused(state, "values", Phase::Values, limit, why)
}

/// The card that asks the person once the values read off the drawing
/// are refused: make the package with the preset's own values (its lands
/// are then held to the drawing), or leave it unmade.
fn values_decision(state: &State, answer: Option<Answer>, status: Status) -> Decision {
    let drawing = Evidence {
        source: Source::Document,
        reference: state.pages.document.clone(),
        page: stated_page(&state.pages),
        location: "drawing".into(),
        quote: state.code.clone(),
    };
    let refusal = Evidence {
        source: Source::Check,
        reference: if state.values_by_generator {
            "library.generate_part".into()
        } else {
            "package-values".into()
        },
        page: 0,
        location: state.generator.clone(),
        quote: pins::cut(state.note.clone()),
    };
    Decision {
        id: "package/values".into(),
        kind: KIND_VALUES.into(),
        // With no preset there are no preset's values to fall back on.
        question: pins::cut(if state.preset.is_empty() {
            format!(
                "{} No preset makes this package: give the values yourself, or leave it unmade?",
                values_trouble(state)
            )
        } else {
            format!(
                "{} Make the package with the preset {}'s own values, give the values yourself, or leave it unmade?",
                values_trouble(state),
                state.preset
            )
        }),
        candidates: [
            (!state.preset.is_empty()).then(|| Candidate {
                value: PRESET_VALUES.into(),
                title: pins::cut(format!(
                    "Make it with the preset {}'s values; the lands are then held to the drawing",
                    state.preset
                )),
                evidence: vec![refusal.clone(), drawing.clone()],
            }),
            Some(Candidate {
                value: EDIT_VALUES.into(),
                title: "Give the values myself, in a table beside the drawing".into(),
                evidence: vec![refusal.clone(), drawing.clone()],
            }),
            Some(Candidate {
                value: UNMADE.into(),
                title: "Leave the package unmade".into(),
                evidence: vec![refusal, drawing],
            }),
        ]
        .into_iter()
        .flatten()
        .collect(),
        answer,
        status,
    }
}

/// What went wrong with the values, in words that say who: the generator
/// refused the values read off the drawing, or the model never gave values
/// that fit the request (cut off, or not in the answer's form).
fn values_trouble(state: &State) -> String {
    if state.values_by_generator {
        format!(
            "The generator {} refuses the values read off the drawing of {}.",
            state.generator, state.part
        )
    } else {
        format!(
            "The model gave no values for {} that fit the request, so the generator {} never saw any.",
            state.part, state.generator
        )
    }
}

/// The package left unmade, as the person or agent chose: their decision recorded,
/// the values item closed, the run cancelled with why.
#[allow(dead_code)]
fn unmade(state: &mut State) -> Vec<Request> {
    unmade_by(state, "person")
}

pub(crate) fn unmade_by(state: &mut State, actor: &str) -> Vec<Request> {
    let by = respondent(actor);
    let decision = values_decision(
        state,
        Some(answer(
            UNMADE,
            by,
            pins::cut(format!(
                "Left unmade by {}: {}",
                actor_phrase(by),
                state.note
            )),
            Vec::new(),
            Confidence::High,
        )),
        Status::Settled,
    );
    let summary = pins::cut(format!(
        "{}: the package was left unmade. {} {}",
        state.part,
        values_trouble(state),
        state.note
    ));
    let mut requests = close_values(state);
    requests.push(Request::Record {
        decisions: vec![decision],
    });
    let result = result(state, "", "", "");
    requests.extend(end(state, Phase::Done, Outcome::Cancelled, summary, result));
    requests
}

/// The values item closed, when it is open.
fn close_values(state: &mut State) -> Vec<Request> {
    let id = core::mem::take(&mut state.values_item);
    if id == 0 {
        return Vec::new();
    }
    state.open.retain(|o| o.id != id);
    vec![Request::Close { id }]
}

/// The person's choices on the values card.
const PRESET_VALUES: &str = "preset";
const EDIT_VALUES: &str = "edit";
const UNMADE: &str = "unmade";

/// The whole plugin: the next state and the requests, from the state and
/// one event. A run that made the part ends with the one summary sentence
/// that counts the questions it left open, read from the ledger as it
/// ends ([`summary_line`]), whichever stage ends it.
pub fn step(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
    let (mut state, mut requests) = steps(state, event)?;
    if !state.stages.is_empty() && !state.counted {
        // A made part's end waits for the ledger's count of the questions
        // left open; the requests before it run first, so it counts them.
        let at = requests.iter().position(|r| {
            matches!(
                r,
                Request::Done {
                    outcome: Outcome::Made | Outcome::Partial,
                    ..
                }
            )
        });
        if let Some(at) = at
            && let Request::Done {
                outcome, result, ..
            } = requests.remove(at)
        {
            // The serialized result owns the review data from here on.
            state.blueprint = Default::default();
            state.review_notes.clear();
            state.review_findings.clear();
            state.check_scan = None;
            state.ending = Some(Ending {
                made: matches!(outcome, Outcome::Made),
                result,
            });
            state.phase = Phase::Ending;
            let entry = open(&mut state, ENDING, 0);
            requests.insert(at, request_for(&state, &entry));
        }
    }
    Ok((state, requests))
}

/// [`step`] before the summary is written.
fn steps(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
    let limit = limits::EVENT_BYTES;
    let (mut state, requests) = match (state, event) {
        (
            None,
            Event::Start {
                inputs,
                policies,
                host,
                ..
            },
        ) => {
            let inputs: Inputs = codec::read(inputs.as_bytes(), limit)
                .map_err(|e| format!("the inputs do not read: {e}"))?;
            let policies: Policies = codec::read(policies.as_bytes(), limit)
                .map_err(|e| format!("the policies do not read: {e}"))?;
            if inputs.datasheets.is_empty() {
                return Err("give at least one datasheet".into());
            }
            let artwork = marking::artwork(&inputs.artwork, &inputs.artwork_licence)?;
            let attempts = |kind: &str| {
                policies
                    .decisions
                    .get(kind)
                    .map_or(1, |policy| policy.attempts.max(1))
            };
            let mut state = State {
                v: STATE_VERSION,
                phase: Phase::Lookup,
                part: inputs.part.trim().to_string(),
                sheets: inputs.datasheets,
                attempts_pages: attempts(KIND_PAGES),
                attempts_code: attempts(KIND_CODE),
                attempts_values: attempts(KIND_VALUES),
                attempt: 1,
                note: String::new(),
                next_id: 1,
                open: Vec::new(),
                outlines: Vec::new(),
                pages: Pages::default(),
                text: String::new(),
                code: String::new(),
                terminals: 0,
                pitch: String::new(),
                choices: Vec::new(),
                choices_total: 0,
                choices_named: false,
                match_handle: String::new(),
                near: Vec::new(),
                form: String::new(),
                mounting: String::new(),
                custom_requested: false,
                custom: custom_pkg::CustomPkgWork::default(),
                drawing_read: false,
                form_generators: None,
                form_constraints: BTreeMap::new(),
                form_diagnostic: String::new(),
                family: None,
                lands_basis: String::new(),
                lands_why: String::new(),
                code_none: false,
                preset_lengths: BTreeMap::new(),
                choice_page: 0,
                generator: String::new(),
                preset: String::new(),
                described: String::new(),
                values: String::new(),
                values_text: String::new(),
                param_list: String::new(),
                lengths: Vec::new(),
                read_params: BTreeMap::new(),
                root_id: 0,
                root_revision: 0,
                footprint_id: 0,
                footprint_revision: 0,
                asked_params: String::new(),
                made_params: String::new(),
                on_page: String::new(),
                not_printed: Vec::new(),
                unchecked: Vec::new(),
                printed: BTreeMap::new(),
                drawn_check: Vec::new(),
                drawn_bounds: BTreeMap::new(),
                preset_only: false,
                values_by_generator: false,
                person_params: BTreeMap::new(),
                values_item: 0,
                values_check: String::new(),
                ask_lands: policies
                    .decisions
                    .get(KIND_VALUES)
                    .is_some_and(|policy| policy.unverified == "ask"),
                differ: String::new(),
                applied: 0,
                differ_applied: String::new(),
                lands: String::new(),
                tokens: 0,
                attempts_pins: attempts(pins::KIND_PINS),
                pin_text: String::new(),
                pin_doc: String::new(),
                pin_page_blind: false,
                pin_page_diagram: false,
                pin_images: Vec::new(),
                pin_image_pages: Vec::new(),
                pin_page_image_read: false,
                pin_page_image_forced: false,
                any_pin_page_image: false,
                page_revise_invalid: 0,
                early_ordering_invalid: 0,
                host_vision: host.vision,
                number_page_blind: false,
                pin_edit: String::new(),
                pin_answer: String::new(),
                count_said: 0,
                pin_kept: 0,
                pin_more: 0,
                pin_more_sent: 0,
                chunk: 0,
                rows_per: 0,
                next_per: 0,
                package_id: 0,
                package_revision: 0,
                pins: String::new(),
                stages: Vec::new(),
                ending: None,
                counted: false,
                type_map: BTreeMap::new(),
                fn_map: BTreeMap::new(),
                fn_texts: Vec::new(),
                fn_cited: 0,
                fn_found: Vec::new(),
                chunk_rows: Vec::new(),
                committed_pins: Vec::new(),
                numbered: 0,
                ep_terminals: 0,
                chunk_attempt: 0,
                table_asks: 0,
                gave_up: String::new(),
                after_row: String::new(),
                after_next: String::new(),
                conflicts: String::new(),
                role_kinds: BTreeMap::new(),
                component_draft: 0,
                doubt: Vec::new(),
                doubt_batches: Vec::new(),
                vote_handle: String::new(),
                vote_rows: Vec::new(),
                vote_progress: pins::VoteProgress::default(),
                vote_sample_handles: Vec::new(),
                vote_sample_readings: Vec::new(),
                vote_samples: vote_samples(&policies),
                split: Vec::new(),
                said: Vec::new(),
                split_batches: Vec::new(),
                check_loading: None,
                peripherals_sent: BTreeMap::new(),
                peripherals_pending: Vec::new(),
                revision: 0,
                modes: modes::Work {
                    attempts: attempts(modes::KIND_DEFAULT),
                    ask: policies
                        .decisions
                        .get(modes::KIND_DEFAULT)
                        .is_some_and(|policy| {
                            policy.unverified == "ask"
                                && policy.methods.iter().any(|m| matches!(m, Method::Person))
                        }),
                    ..modes::Work::default()
                },
                devices: devmodes::Work {
                    attempts: attempts(devmodes::KIND_MODE),
                    ..devmodes::Work::default()
                },
                marking: marking::Marking::new(
                    attempts(marking::KIND_MARKING),
                    policies
                        .decisions
                        .get(marking::KIND_MARKING)
                        .is_some_and(|policy| policy.unverified == "ask"),
                )
                .with_artwork(artwork),
                name_text: String::new(),
                asking: None,
                mpn: String::new(),
                mpn_source: String::new(),
                manufacturer: String::new(),
                part_draft: 0,
                publish_with: Vec::new(),
                ratings: Default::default(),
                blueprint: Default::default(),
                review_notes: Vec::new(),
                review_findings: Vec::new(),
                review_cursor: 0,
                check_scan: None,
                blocked: Vec::new(),
                publishing: String::new(),
                report: String::new(),
                published_revision: 0,
                published_part: [0, 0],
                folder: Default::default(),
                folder_preview: String::new(),
                personal: String::new(),
                creating: false,
                folders: Vec::new(),
                folder_choice: String::new(),
                reused: false,
                drafts_kept: Vec::new(),
                drafts_created: Vec::new(),
                rules: rules::Rules::new(
                    attempts(rules::KIND_RULE),
                    policies
                        .decisions
                        .get(rules::KIND_RULE)
                        .is_some_and(|policy| policy.unverified == "ask"),
                ),
                number_page: 0,
                table_rows: String::new(),
                table_header: Vec::new(),
                number_search: 0,
                number_best: [0, 0],
                maker: publish::MakerRead::new(attempts(publish::KIND_MAKER)),
                description: String::new(),
                values_actor: String::new(),
                folder_actor: String::new(),
                custom_mpn: String::new(),
                custom_mpn_actor: String::new(),
                pin_polarity_evidence: String::new(),
                page_revisions: 0,
                ordering_scheme_page: 0,
                pending_scheme: None,
                mpn_derivation: Vec::new(),
                keepout_page: 0,
            };
            let requests = ask(&mut state, "lookup", Phase::Lookup);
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
                let result = result(&state, "", "", "");
                end(
                    &mut state,
                    Phase::Cancelled,
                    Outcome::Cancelled,
                    "Stopped.".into(),
                    result,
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
                cut,
                refusal,
                revision,
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            // The document's revision as of the last call: the one an
            // import is prepared against.
            if let Some(revision) = revision {
                state.revision = revision;
            }
            let requests = match (entry.what.as_str(), refusal) {
                (ENDING, _) => ended(&mut state, &view, cut),
                (what, refusal) if what.starts_with("custom-") => {
                    custom_pkg::replied(&mut state, what, handle, &view, refusal.as_ref())
                }
                (what, refusal) if what.starts_with("mark-") => {
                    marking::replied(&mut state, what, entry.sheet, handle, &view, refusal)
                }
                ("ratings-cite", _) if cut => {
                    ratings::omit(&mut state, "The source text was truncated.")
                }
                (what, refusal) if what.starts_with("ratings-") => {
                    ratings::replied(&mut state, what, handle, &view, refusal.as_ref())
                }
                (what, refusal) if what.starts_with("blueprint-") => {
                    blueprints::replied(&mut state, what, handle, &view, refusal.as_ref(), cut)
                }
                (what, refusal) if what.starts_with("pub-") => {
                    publish::replied(&mut state, what, handle, &view, refusal.as_ref(), cut)
                }
                (what, refusal) if what.starts_with("rule-") => {
                    rules::replied(&mut state, what, entry.sheet, handle, &view, refusal)
                }
                (what, refusal) if what.starts_with("dev-") => {
                    devmodes::replied(&mut state, what, handle, &view, refusal)
                }
                ("lookup-here", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Here {
                        #[serde(rename = "/result/results/*/entry/mpn", default)]
                        mpns: Vec<String>,
                        #[serde(rename = "/result/results/*/entry/lineage", default)]
                        lineages: Vec<u64>,
                        #[serde(rename = "/result/results/*/entry/revision", default)]
                        revisions: Vec<u64>,
                    }
                    let here: Here = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Here::default(),
                    };
                    // Published Parts only (a draft has no revision): the
                    // three lists are one row each, else none is trusted.
                    let aligned = here.mpns.len() == here.lineages.len()
                        && here.mpns.len() == here.revisions.len();
                    let row = here
                        .mpns
                        .iter()
                        .zip(&here.lineages)
                        .zip(&here.revisions)
                        .find(|((mpn, _), _)| **mpn == state.mpn)
                        .filter(|_| aligned)
                        .map(|((_, lineage), revision)| [*lineage, *revision]);
                    match row {
                        Some(part) => {
                            state.reused = true;
                            state.published_part = part;
                            ask(&mut state, "pub-sources", Phase::Publish)
                        }
                        // In a library folder, or not published here: as
                        // found, nothing to give a folder from this project.
                        None => {
                            let mpn = state.mpn.clone();
                            let summary =
                                format!("{mpn} is already in your library. Nothing was made.");
                            let result = text_map(&[("mpn", mpn), ("path", "reused".into())]);
                            end(&mut state, Phase::Done, Outcome::Made, summary, result)
                        }
                    }
                }
                ("lookup", refusal) => {
                    // A library that cannot be searched holds no such part.
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Hits {
                        #[serde(rename = "/result/results/*/entry/mpn", default)]
                        mpns: Vec<Option<String>>,
                    }
                    let hits: Hits = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Hits::default(),
                    };
                    let known = hits
                        .mpns
                        .into_iter()
                        .flatten()
                        .find(|mpn| names(&state.part, mpn));
                    match known {
                        Some(mpn) => {
                            let found = decision(
                                "part/known",
                                KIND_KNOWN,
                                format!("Is {} in a library already?", state.part),
                                answer(
                                    &mpn,
                                    "rule:library-search",
                                    "A part of the library carries this part number.".into(),
                                    Vec::new(),
                                    Confidence::High,
                                ),
                                Status::Settled,
                            );
                            // Nothing is made. Whether this project has it
                            // published decides what is offered next.
                            state.mpn = mpn;
                            let mut requests = vec![Request::Record {
                                decisions: vec![found],
                            }];
                            requests.extend(ask(&mut state, "lookup-here", Phase::Lookup));
                            requests
                        }
                        None => {
                            let absent = decision(
                                "part/known",
                                KIND_KNOWN,
                                format!("Is {} in a library already?", state.part),
                                answer(
                                    "no",
                                    "rule:library-search",
                                    "No part of the library carries this part number.".into(),
                                    Vec::new(),
                                    Confidence::High,
                                ),
                                Status::Settled,
                            );
                            let mut requests = vec![Request::Record {
                                decisions: vec![absent],
                            }];
                            // The outlines, a parallel group.
                            state.phase = Phase::Outlines;
                            for sheet in 0..state.sheets.len() {
                                let entry =
                                    open(&mut state, "outline", u32::try_from(sheet).unwrap_or(0));
                                requests.push(request_for(&state, &entry));
                            }
                            requests
                        }
                    }
                }
                ("pin-terminals", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Count {
                        #[serde(rename = "/terminals", default)]
                        terminals: u32,
                    }
                    // The made package's count when the engine gives one;
                    // else the pages'.
                    if refusal.is_none() {
                        let count: Count = crate::decoded(&view, "the engine's reply")?;
                        if count.terminals > 0 {
                            state.terminals = count.terminals;
                        }
                    }
                    if state.terminals == 0 {
                        pins::finish(
                            &mut state,
                            "unread",
                            "The made package's terminals could not be counted, so the pin table cannot be read against them.",
                        )
                    } else {
                        ask(&mut state, "pin-read", Phase::PinText)
                    }
                }
                ("pin-read", Some(refusal)) => pins::finish(&mut state, "unread", &refusal.message),
                ("pin-read", None) => {
                    state.pin_text = handle;
                    if state.fn_texts.len() < state.pages.function_reads().len() {
                        ask(&mut state, "pin-fread", Phase::PinText)
                    } else if state.type_map.is_empty() {
                        ask(&mut state, "pin-map", Phase::PinText)
                    } else {
                        ask(&mut state, "pins", Phase::Pins)
                    }
                }
                // The function table's page, read beside the pin table's.
                ("pin-fread", refusal) => {
                    // A table that cannot be read leaves its functions to the
                    // row's type; the run goes on.
                    state.fn_texts.push(if refusal.is_none() {
                        handle
                    } else {
                        String::new()
                    });
                    if state.fn_texts.len() < state.pages.function_reads().len() {
                        ask(&mut state, "pin-fread", Phase::PinText)
                    } else if state.type_map.is_empty() {
                        ask(&mut state, "pin-map", Phase::PinText)
                    } else {
                        ask(&mut state, "pins", Phase::Pins)
                    }
                }
                // Without its map the types settle no direction: each row
                // stays unverified, which is not wrong.
                ("pin-map", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Codes {
                        #[serde(rename = "/codes", default)]
                        codes: BTreeMap<String, Vec<String>>,
                        #[serde(rename = "/functions", default)]
                        functions: BTreeMap<String, Vec<String>>,
                    }
                    if refusal.is_none() {
                        let read: Codes = crate::decoded(&view, "the engine's reply")?;
                        state.type_map = read.codes;
                        state.fn_map = read.functions;
                    }
                    ask(&mut state, "pin-roles", Phase::PinText)
                }
                // Without its map no role is known to carry one signal.
                ("pin-roles", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Kinds {
                        #[serde(rename = "/kinds", default)]
                        kinds: BTreeMap<String, pins::RoleKind>,
                    }
                    if refusal.is_none() {
                        let read: Kinds = crate::decoded(&view, "the engine's reply")?;
                        state.role_kinds = read.kinds;
                    }
                    ask(&mut state, "pins", Phase::Pins)
                }
                // Dropped and drafted again as one step: on from the new
                // component draft.
                ("drafts-discard", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Redrafted {
                        #[serde(rename = "/outcomes/*/ids", default)]
                        ids: Vec<Vec<u64>>,
                    }
                    let redrafted: Redrafted = crate::decoded(&view, "the engine's reply")?;
                    state.component_draft = redrafted
                        .ids
                        .last()
                        .and_then(|ids| ids.first().copied())
                        .unwrap_or(state.root_id);
                    ask(&mut state, "pin-preview", Phase::PinPreview)
                }
                (what @ ("drafts-discard" | "drafts-undo"), Some(refusal)) => {
                    let why = pins::cut(format!(
                        "the made part could not be drafted ({what}): {}",
                        refusal.message
                    ));
                    let mut requests = vec![Request::Record {
                        decisions: vec![pins::pins_decision(&state, false, &why)],
                    }];
                    requests.extend(pins::finish(&mut state, "unread", &why));
                    requests
                }
                // The made part drafted: the pins are previewed onto its
                // component draft. Drafts it had already (an earlier run's, or
                // the person's edits) are never gone on with silently: the
                // person chooses first.
                ("pin-draft", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Drafted {
                        #[serde(rename = "/outcome/ids", default)]
                        ids: Vec<u64>,
                        #[serde(rename = "/outcome/kept", default)]
                        kept: Vec<u64>,
                    }
                    let drafted: Drafted = crate::decoded(&view, "the engine's reply")?;
                    state.component_draft = drafted.ids.first().copied().unwrap_or(state.root_id);
                    if drafted.kept.is_empty() {
                        ask(&mut state, "pin-preview", Phase::PinPreview)
                    } else {
                        state.drafts_kept = drafted.kept;
                        state.drafts_created = drafted.ids;
                        state.asking = Some(pins::drafts_decision(&state));
                        ask(&mut state, "drafts-ask", Phase::PinPreview)
                    }
                }
                // Stopped: what this run drafted is dropped again; the run
                // ends with the drafts as they were.
                ("drafts-undo", None) => {
                    let summary = pins::cut(format!(
                        "Stopped: {} has drafts, kept as they are.",
                        state.part
                    ));
                    let result = result(&state, "", "", "");
                    end(
                        &mut state,
                        Phase::Cancelled,
                        Outcome::Cancelled,
                        summary,
                        result,
                    )
                }
                ("pin-draft", Some(refusal)) => {
                    let why = pins::cut(format!(
                        "the made part could not be drafted: {}",
                        refusal.message
                    ));
                    let mut requests = vec![Request::Record {
                        decisions: vec![pins::pins_decision(&state, false, &why)],
                    }];
                    requests.extend(pins::finish(&mut state, "unread", &why));
                    requests
                }
                // The person's directions are written: advance to the next
                // split batch if any remain, else preview again so the import
                // applies what was previewed.
                ("pin-fix", None) => {
                    state.pin_edit.clear();
                    if !state.split_batches.is_empty() {
                        pins::start_check_batch(&mut state)
                    } else {
                        ask(&mut state, "pin-preview", Phase::PinPreview)
                    }
                }
                ("pin-fix", Some(refusal)) => {
                    state.pin_edit.clear();
                    pins::finish(
                        &mut state,
                        "read",
                        &pins::cut(format!(
                            "the person's directions were refused: {}",
                            refusal.message
                        )),
                    )
                }
                ("pin-vote-read", None) => pins::vote_chunk_loaded(&mut state, &view, cut),
                ("pin-vote-read", Some(_)) => pins::vote_chunk_loaded(&mut state, "", true),
                ("pin-vote-sample", None) => pins::vote_sample_loaded(&mut state, &view, cut),
                ("pin-vote-sample", Some(_)) => pins::vote_sample_loaded(&mut state, "", true),
                ("pin-check-vote", None) => pins::check_vote_loaded(&mut state, &view, cut),
                ("pin-check-vote", Some(_)) => pins::check_vote_loaded(&mut state, "", true),
                ("pin-check-orig", None) => pins::check_orig_loaded(&mut state, &view, cut),
                ("pin-check-orig", Some(_)) => pins::check_orig_loaded(&mut state, "", true),
                // The pins are applied: on to step 3. (The stage chain,
                // `next`, takes this line when the modes and rules arrive.)
                // The pins applied: the marking, then the publish (P6).
                ("pin-apply", None) => pins::finish(&mut state, "applied", ""),
                ("pin-apply", Some(refusal)) => pins::finish(
                    &mut state,
                    "read",
                    &pins::cut(format!("the import was refused: {}", refusal.message)),
                ),
                ("pin-preview", Some(refusal)) => {
                    pins::recount(&mut state, refusal.message.clone())
                }
                ("pin-preview", None) => {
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
                    let found: Found = crate::decoded(&view, "the engine's reply")?;
                    let findings: Vec<(String, String)> = found
                        .findings
                        .into_iter()
                        .map(|f| (f.code, f.message))
                        .collect();
                    match pins::previewed(&findings) {
                        Some(why) => pins::recount(&mut state, why),
                        // The rows the rules left open go to the vote.
                        None if pins::has_doubt(&state) && state.vote_samples > 0 => {
                            pins::start_vote(&mut state)
                        }
                        None => pins::counted(&mut state),
                    }
                }
                ("pin-cite", refusal) => {
                    // For multi-page pin tables (up to 32 pages) whose combined text
                    // exceeds EVENT_BYTES, fall back to a bounded per-chunk page read.
                    if (refusal.is_some() || cut) && state.pages.pin_page_list().len() > 1 {
                        ask(&mut state, "pin-cite-chunk", Phase::PinCite)
                    } else {
                        #[derive(Default, Deserialize)]
                        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                        struct Page {
                            #[serde(rename = "/text", default)]
                            text: String,
                        }
                        let page: Page = match refusal {
                            None => crate::decoded(&view, "the engine's reply")?,
                            Some(_) => Page::default(),
                        };
                        handle_pin_cite(&mut state, &page.text, true)
                    }
                }
                ("pin-cite-chunk", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Page {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let page: Page = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Page::default(),
                    };
                    handle_pin_cite(&mut state, &page.text, true)
                }
                ("pin-page-image", refusal) => {
                    pins::page_image_replied(&mut state, handle, refusal.as_ref())
                }
                ("pin-erratum-cite", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Page {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let page: Page = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Page::default(),
                    };
                    pins::erratum_cite_replied(&mut state, &page.text, refusal.as_ref(), false)
                }
                ("pin-erratum-image-cite", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Page {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let page: Page = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Page::default(),
                    };
                    pins::erratum_cite_replied(&mut state, &page.text, refusal.as_ref(), true)
                }
                ("pin-ep-cite", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Page {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let page: Page = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Page::default(),
                    };
                    match pins::verify_exposed_pad_on_package_pages(&mut state, &page.text) {
                        Some(why) if state.host_vision => {
                            let mut pkg_pages = state.pages.package_page_list();
                            pkg_pages.truncate(4);
                            if pkg_pages.is_empty() {
                                pins::refused(&mut state, why)
                            } else {
                                state.note = format!(
                                    "The exposed pad could not be verified in extracted text of the package drawing pages ({why}). Confirm the exposed pad visually from the rendered package page image(s)."
                                );
                                state.pin_image_pages = pkg_pages;
                                state.pin_images.clear();
                                state.pin_page_image_read = false;
                                ask(&mut state, "pin-page-image", Phase::PinText)
                            }
                        }
                        Some(why) => pins::refused(&mut state, why),
                        None => pins::check_errata_and_advance(&mut state, &page.text),
                    }
                }
                ("pin-fcite", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Page {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let page: Page = match refusal {
                        None => crate::decoded(&view, "the engine's reply")?,
                        Some(_) => Page::default(),
                    };
                    pins::fcited(&mut state, &page.text)
                }
                ("pin-edit", Some(refusal)) => pins::refused(
                    &mut state,
                    format!("The rows do not make a pinout: {}", refusal.message),
                ),
                ("pin-edit", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Edited {
                        #[serde(rename = "/handle", default)]
                        handle: String,
                    }
                    let edited: Edited = crate::decoded(&view, "the engine's reply")?;
                    if !edited.handle.is_empty() {
                        state.pin_doc = edited.handle;
                    }
                    state.pin_edit.clear();
                    if let Some(numbered) = pins::numbered_of(&view) {
                        state.numbered = numbered;
                    }
                    pins::note_renamed(&mut state, &view);
                    // A row too large for one edit: its other functions next,
                    // read again from the answer.
                    if state.pin_more == 0 {
                        let ep_in_chunk =
                            state.chunk_rows.iter().filter(|r| is_ep_pin_row(r)).count() as u32;
                        state.ep_terminals = state.ep_terminals.saturating_add(ep_in_chunk);
                        pins::written(&mut state)
                    } else {
                        state.pin_more_sent = 1;
                        ask(&mut state, "pin-reread", Phase::PinEdit)
                    }
                }
                ("pin-reread", Some(refusal)) => pins::refused(
                    &mut state,
                    format!("The rows could not be read again: {}", refusal.message),
                ),
                // Edit 0 is the row with the functions that fit; the rest add.
                ("pin-reread", None) => match pins::more_params(&state, &view, cut) {
                    Ok(params) => {
                        state.pin_edit = params;
                        let next = if state.pin_more_sent == 0 {
                            "pin-edit"
                        } else {
                            "pin-more"
                        };
                        ask(&mut state, next, Phase::PinEdit)
                    }
                    Err(why) => pins::refused(&mut state, why),
                },
                ("pin-more", Some(refusal)) => pins::refused(
                    &mut state,
                    format!("The rows do not make a pinout: {}", refusal.message),
                ),
                ("pin-more", None) => {
                    state.pin_edit.clear();
                    if let Some(numbered) = pins::numbered_of(&view) {
                        state.numbered = numbered;
                    }
                    pins::note_renamed(&mut state, &view);
                    state.pin_more_sent = state.pin_more_sent.saturating_add(1);
                    if state.pin_more_sent > state.pin_more {
                        let ep_in_chunk =
                            state.chunk_rows.iter().filter(|r| is_ep_pin_row(r)).count() as u32;
                        state.ep_terminals = state.ep_terminals.saturating_add(ep_in_chunk);
                        pins::written(&mut state)
                    } else {
                        ask(&mut state, "pin-reread", Phase::PinEdit)
                    }
                }
                ("pin-count", Some(refusal)) => pins::recount(&mut state, refusal.message.clone()),
                ("pin-count", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Counted {
                        #[serde(rename = "/ok", default)]
                        ok: bool,
                        #[serde(rename = "/terminals", default)]
                        terminals: u32,
                        #[serde(rename = "/missing", default)]
                        missing: Vec<String>,
                        #[serde(rename = "/duplicated", default)]
                        duplicated: Vec<pins::Duplicated>,
                        #[serde(rename = "/words", default)]
                        words: Vec<String>,
                    }
                    let counted: Counted = crate::decoded(&view, "the engine's reply")?;
                    // A number two rows of other names give: a conflict.
                    for twice in &counted.duplicated {
                        if let Some(conflict) = pins::named_twice(twice) {
                            pins::add_conflict(&mut state, &conflict);
                        }
                    }
                    if !state.conflicts.is_empty() {
                        // Reading again cannot settle which answer stands:
                        // the person does.
                        pins::conflicted(&mut state)
                    } else if counted.ok {
                        // The package's own count, where the model gave none.
                        if state.terminals == 0 {
                            state.terminals = counted.terminals;
                        }
                        if state.custom.active && state.component_draft > 0 {
                            ask(&mut state, "pin-preview", Phase::PinPreview)
                        } else {
                            ask(&mut state, "pin-draft", Phase::PinPreview)
                        }
                    } else {
                        // What is still open first, so it survives a cut note.
                        let open = if counted.missing.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "Terminals with no row yet: {}. ",
                                pins::runs(&counted.missing)
                            )
                        };
                        pins::recount(
                            &mut state,
                            format!(
                                "{open}The rows do not number the package's terminals: {}",
                                counted.words.join(" ")
                            ),
                        )
                    }
                }
                // The generator's own typed refusal of the values (`param.*`): its
                // words go back to the model, then to the person on the values
                // card.
                ("make", Some(refusal)) if refusal.code.starts_with("param.") => {
                    state.values_by_generator = true;
                    values_refused(
                        &mut state,
                        format!("The generator refused these values: {}", refusal.message),
                    )
                }
                // Any other refusal is not about the values: no choice of
                // values answers it. The run ends with it in its own words on
                // the package's line.
                ("make", Some(refusal)) => failed(
                    &mut state,
                    STAGE_PACKAGE,
                    &format!(
                        "Making the package was refused ({}): {}",
                        refusal.code, refusal.message
                    ),
                ),
                ("match", Some(refusal)) => {
                    // The engine could not read what the model gave of the
                    // package: its words go back to the model.
                    let limit = state.attempts_code;
                    refused(
                        &mut state,
                        "package",
                        Phase::Package,
                        limit,
                        format!("The package as given does not read: {}", refusal.message),
                    )
                }
                // The lands could not be compared (nothing stated, a
                // footprint the engine does not find): the package stands,
                // unverified, with the engine's words.
                ("lands", Some(refusal)) => made(&mut state, "unchecked", false, &refusal.message),
                ("params", refusal) => {
                    // The values as printed, in the generator's units: the
                    // plugin converts each length and takes each range's
                    // middle. What does not read goes back to the model.
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct View {
                        #[serde(rename = "/params", default)]
                        params: BTreeMap<String, lengths::Given>,
                        #[serde(rename = "/keepout", default)]
                        keepout: Option<values::KeepoutBlock>,
                    }
                    let given: View = match refusal {
                        None if !cut => crate::decoded(&view, "the engine's reply")?,
                        _ => View::default(),
                    };
                    match lengths::convert_with_trace(&given.params, &state.lengths) {
                        Err(why) => {
                            state.values_by_generator = false;
                            state.drawn_bounds.clear();
                            values_refused(&mut state, why)
                        }
                        Ok(lengths::ConvertedParams {
                            mut params, bounds, ..
                        }) => {
                            state.drawn_bounds = bounds
                                .iter()
                                .filter_map(|(k, b)| match b {
                                    lengths::Bounds {
                                        min: Some(lo),
                                        nom: None,
                                        max: Some(hi),
                                    } if lo != hi && state.lengths.iter().any(|l| l == k) => {
                                        Some((k.clone(), [*lo, *hi]))
                                    }
                                    _ => None,
                                })
                                .collect();
                            for (k, g) in &given.params {
                                if let lengths::Given::Extent { inner, outer } = g
                                    && state.lengths.iter().any(|l| l == k)
                                    && let (Some(inner_nm), Some(outer_nm)) =
                                        (lengths::length_nm(inner), lengths::length_nm(outer))
                                {
                                    state.drawn_bounds.insert(
                                        k.clone(),
                                        [inner_nm.min(outer_nm), inner_nm.max(outer_nm)],
                                    );
                                }
                            }
                            match values::apply_module_keepout(
                                &state.generator,
                                &mut params,
                                given.keepout.as_ref(),
                            ) {
                                Err(why) => {
                                    state.values_by_generator = false;
                                    state.drawn_bounds.clear();
                                    let requests = values_refused(&mut state, why);
                                    return Ok((state, requests));
                                }
                                Ok((_, keepout_page)) => {
                                    state.keepout_page = keepout_page;
                                }
                            }
                            // No preset: the form decides its own choices, and
                            // a value the family needs that the model left out
                            // goes back, never to a generator default.
                            if let Some(family) = &state.family {
                                for (key, value) in &family.set {
                                    params.insert(key.clone(), lengths::Param::Text(value.clone()));
                                }
                                let missing = forms::missing(family, &params);
                                if !missing.is_empty() {
                                    state.values_by_generator = false;
                                    state.drawn_bounds.clear();
                                    let why = format!(
                                        "No preset makes this package, so these values must come from the drawing, and the answer leaves them out: {}. Give each as the drawing prints it.",
                                        missing.join(", ")
                                    );
                                    let requests = values_refused(&mut state, why);
                                    return Ok((state, requests));
                                }
                            }
                            // The generator makes a part once per set of
                            // parameters: when only what the land pattern
                            // states has changed, the made lands are
                            // compared again.
                            state.asked_params = match refusal {
                                None if !cut => codec::hex(&codec::sha256(
                                    json(&lengths::Bare(&params)).as_bytes(),
                                )),
                                _ => String::new(),
                            };
                            state.read_params = params;
                            let mut requests: Vec<Request> = held_to_drawing(&state)
                                .map(|decision| Request::Record {
                                    decisions: vec![decision],
                                })
                                .into_iter()
                                .collect();
                            requests.extend(ask(&mut state, "stated", Phase::Checking));
                            requests
                        }
                    }
                }
                ("stated", refusal) => {
                    // Which lengths the answer states: each is held to
                    // the page it was read off, a group of calls at once.
                    use sparksmith_generator_sdk::step::serde::de::IgnoredAny;
                    let one =
                        |one: &Option<lengths::One>| one.as_ref().is_some_and(|one| one.value);
                    let bare =
                        |one: &Option<lengths::One>| one.as_ref().is_some_and(|one| one.bare);
                    type One = lengths::One;
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Size {
                        #[serde(default)]
                        width: Option<IgnoredAny>,
                        #[serde(default)]
                        length: Option<IgnoredAny>,
                    }
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Stated {
                        #[serde(default)]
                        pitch: Option<One>,
                        #[serde(default)]
                        row_span: Option<One>,
                        #[serde(default)]
                        pad: Option<Size>,
                        #[serde(default)]
                        exposed_pad: Option<Size>,
                    }
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct View {
                        #[serde(rename = "/stated", default)]
                        stated: Option<Stated>,
                    }
                    let stated = match refusal {
                        None => crate::decoded::<View>(&view, "the engine's reply")?
                            .stated
                            .unwrap_or_default(),
                        Some(_) => Stated::default(),
                    };
                    let size = |size: &Option<Size>| {
                        size.as_ref().map_or((false, false), |size| {
                            (size.width.is_some(), size.length.is_some())
                        })
                    };
                    // `stated` in its shape, or back to the model with what
                    // to change: a bare number where {"value": …} is asked
                    // for is never compared silently.
                    let shapeless = bare(&stated.pitch) || bare(&stated.row_span);
                    let (pad, exposed) = (size(&stated.pad), size(&stated.exposed_pad));
                    // In the order of [`STATED`].
                    let given = [
                        one(&stated.pitch),
                        one(&stated.row_span),
                        pad.0,
                        pad.1,
                        exposed.0,
                        exposed.1,
                    ];
                    state.on_page.clear();
                    state.not_printed.clear();
                    state.unchecked.clear();
                    state.printed.clear();
                    state.phase = Phase::Checking;
                    let mut requests = Vec::new();
                    if shapeless {
                        state.values_by_generator = false;
                        let requests = values_refused(
                            &mut state,
                            "In `stated`, give pitch and row_span each as an object with the number under value, such as \"pitch\": {\"value\": 0.95}, not as a bare number.".into(),
                        );
                        return Ok((state, requests));
                    }
                    // Hold each length read off the drawing to its cited page
                    // (for both preset and family runs), and on the family path
                    // turn a printed land pattern into the family's own land
                    // parameters (otherwise the generator's estimate).
                    state.drawn_check.clear();
                    let numbers = match refusal {
                        None => stated_numbers(&view)?,
                        Some(_) => BTreeMap::new(),
                    };
                    let any_stated = given.iter().any(|&g| g);
                    for (k, v) in &state.read_params {
                        if !state.lengths.iter().any(|l| l == k)
                            || is_non_datasheet_param(k)
                            || drawn_page(&state.pages, k) == 0
                        {
                            continue;
                        }
                        if state.family.is_none()
                            && state.pages.land_pattern == 0
                            && !any_stated
                            && is_land_param(k)
                            && !k.starts_with("keepout_")
                        {
                            continue;
                        }
                        if let Some(&[lo, hi]) = state.drawn_bounds.get(k) {
                            state.drawn_check.push((k.clone(), lo));
                            state.drawn_check.push((k.clone(), hi));
                        } else if let lengths::Param::Whole(nm) = v {
                            if k == "overall_height_max"
                                && is_derived_overall_height_max(&state, *nm)
                            {
                                continue;
                            }
                            state.drawn_check.push((k.clone(), *nm));
                        }
                    }
                    if state.family.is_some() {
                        from_land_pattern(&mut state, &numbers);
                    }
                    if forms::apply_gull_wing_exposed_pad(
                        &state.generator,
                        &numbers,
                        &mut state.read_params,
                    ) && !state.asked_params.is_empty()
                    {
                        state.asked_params = codec::hex(&codec::sha256(
                            json(&lengths::Bare(&state.read_params)).as_bytes(),
                        ));
                    }
                    if state.generator == "module" {
                        for key in ["keepout_left", "keepout_right", "keepout_top"] {
                            if let Some(lengths::Param::Whole(nm)) = state.read_params.get(key)
                                && *nm > 0
                                && !state.drawn_check.iter().any(|(k, _)| k == key)
                            {
                                state.drawn_check.push((key.to_string(), *nm));
                            }
                        }
                    }
                    for (at, given) in given.iter().enumerate() {
                        if *given {
                            let entry = open(&mut state, "printed", u32::try_from(at).unwrap_or(0));
                            requests.push(request_for(&state, &entry));
                        }
                    }
                    for at in 0..state.drawn_check.len() {
                        let entry = open(&mut state, "drawn", u32::try_from(at).unwrap_or(0));
                        requests.push(request_for(&state, &entry));
                    }
                    if requests.is_empty() {
                        state.on_page = "none".into();
                        make_or_compare(&mut state)
                    } else {
                        requests
                    }
                }
                ("printed" | "drawn" | "drawn-outer", refusal) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct OnPage {
                        #[serde(rename = "/found", default)]
                        found: bool,
                        #[serde(rename = "/page_text", default)]
                        page_text: String,
                        #[serde(rename = "/words", default)]
                        words: String,
                        #[serde(rename = "/matches/*/words", default)]
                        around: Vec<String>,
                        #[serde(rename = "/elsewhere", default)]
                        elsewhere: Vec<u32>,
                    }
                    let is_drawn = matches!(entry.what.as_str(), "drawn" | "drawn-outer");
                    let is_drawn_outer = entry.what == "drawn-outer";
                    let (what, name, drawn_nm) = if is_drawn {
                        let (key, nm) = state
                            .drawn_check
                            .get(entry.sheet as usize)
                            .map_or(("", None), |(k, nm)| (k.as_str(), Some(*nm)));
                        (key, key, nm)
                    } else {
                        let (what, _, name) = STATED
                            .get(entry.sheet as usize)
                            .copied()
                            .unwrap_or_default();
                        (what, name, None)
                    };
                    let format_missing = |words: &str| {
                        if let Some(nm) = drawn_nm
                            && state.drawn_bounds.contains_key(what)
                        {
                            let shown = values::mm(nm);
                            if !words.contains(&shown) {
                                return format!("{name} ({shown} mm): {words}");
                            }
                        }
                        format!("{name}: {words}")
                    };
                    let mut extra_requests = Vec::new();
                    match refusal {
                        // The engine could not take the value as a number.
                        Some(refusal) => {
                            let msg = format_missing(&refusal.message);
                            if !state.unchecked.contains(&msg) {
                                state.unchecked.push(msg);
                            }
                        }
                        None => {
                            let on: OnPage = crate::decoded(&view, "the engine's reply")?;
                            // The other package page counts too where the land
                            // pattern has a page of its own, and two-page outline
                            // + mechanical-data spreads place the table on
                            // `drawing + 1`.
                            let queried_page = if is_drawn {
                                drawn_page(&state.pages, what)
                            } else {
                                stated_page(&state.pages)
                            };
                            let next_drawing_allowed = state.pages.drawing > 0
                                && (state.pages.land_pattern == 0
                                    || state.pages.drawing < state.pages.land_pattern);
                            let other = if queried_page == state.pages.drawing {
                                (state.pages.land_pattern > 0
                                    && on.elsewhere.contains(&state.pages.land_pattern))
                                    || (next_drawing_allowed
                                        && on.elsewhere.contains(&(state.pages.drawing + 1)))
                            } else {
                                state.pages.drawing > 0
                                    && on.elsewhere.contains(&state.pages.drawing)
                            };
                            // A drawing prints its numbers bare, under a note
                            // that its dimensions are in millimetres: the
                            // number printed on the page, without its unit
                            // beside it, counts as printed.
                            let bare = !on.around.is_empty();
                            if on.found || other || bare {
                                if let Some(words) = on.around.first() {
                                    let mut words = words.clone();
                                    if words.len() > MAX_QUOTE {
                                        let mut end = MAX_QUOTE;
                                        while !words.is_char_boundary(end) {
                                            end -= 1;
                                        }
                                        words.truncate(end);
                                    }
                                    state.printed.entry(what.to_string()).or_insert(words);
                                }
                            } else if on.page_text == "text" {
                                // When a land pattern prints outer pad-to-pad
                                // span (`Y1 = land_span + land_length`) instead
                                // of centre-to-centre `land_span`, verify that
                                // printed outer span before refusing.
                                let can_check_outer = entry.what == "drawn"
                                    && matches!(what, "land_span" | "land_row_span")
                                    && !state.drawn_bounds.contains_key(what)
                                    && matches!(
                                        state.read_params.get("land_length"),
                                        Some(lengths::Param::Whole(ll)) if *ll > 0
                                    );
                                if can_check_outer {
                                    let fallback = open(&mut state, "drawn-outer", entry.sheet);
                                    extra_requests.push(request_for(&state, &fallback));
                                } else {
                                    let words = if is_drawn_outer {
                                        format!("page {queried_page} does not print it")
                                    } else {
                                        on.words.clone()
                                    };
                                    let msg = format_missing(&words);
                                    if !state.not_printed.contains(&msg) {
                                        state.not_printed.push(msg);
                                    }
                                }
                            } else {
                                let msg = format_missing(&on.words);
                                if !state.unchecked.contains(&msg) {
                                    state.unchecked.push(msg);
                                }
                            }
                        }
                    }
                    if state
                        .open
                        .iter()
                        .any(|o| matches!(o.what.as_str(), "printed" | "drawn" | "drawn-outer"))
                    {
                        extra_requests
                    } else {
                        // On datasheets where a separate `land_pattern` page pairs
                        // a text mechanical-data table with a vector/raster
                        // recommended-footprint figure (e.g. ST `Figure XX.
                        // recommended footprint` + `Table XX (continued)`), none
                        // of `land_length` or `land_*span` appear in the page's
                        // text layer. Treat those missing `land_*` params as
                        // unchecked artwork rather than refusing a preset run.
                        if state.family.is_none()
                            && !state.not_printed.is_empty()
                            && state.pages.land_pattern > 0
                            && state.pages.land_pattern != state.pages.drawing
                        {
                            let checked_land_geom: Vec<&str> = state
                                .drawn_check
                                .iter()
                                .map(|(k, _)| k.as_str())
                                .filter(|k| {
                                    matches!(
                                        *k,
                                        "land_length"
                                            | "land_inner_span"
                                            | "land_outer_span"
                                            | "land_row_span"
                                            | "land_span"
                                    )
                                })
                                .collect();
                            let has_len = checked_land_geom.contains(&"land_length");
                            let has_span = checked_land_geom.iter().any(|k| *k != "land_length");
                            let none_printed_on_lp = checked_land_geom
                                .iter()
                                .all(|k| !state.printed.contains_key(*k));
                            if has_len && has_span && none_printed_on_lp {
                                let mut kept = Vec::new();
                                for msg in core::mem::take(&mut state.not_printed) {
                                    let key = msg.split([':', ' ']).next().unwrap_or("");
                                    if is_land_param(key) && !key.starts_with("keepout_") {
                                        if !state.unchecked.contains(&msg) {
                                            state.unchecked.push(msg);
                                        }
                                    } else {
                                        kept.push(msg);
                                    }
                                }
                                state.not_printed = kept;
                            }
                        }
                        if !state.not_printed.is_empty() {
                            state.on_page = "missing".into();
                            let told = state.not_printed.join("; ");
                            if state.attempt < state.attempts_values {
                                // The model read a value the page does not
                                // print: it reads again, with the page's say.
                                state.attempt += 1;
                                state.drawn_check.clear();
                                state.drawn_bounds.clear();
                                let page = stated_page(&state.pages);
                                let where_pages = if state.pages.land_pattern > 0
                                    && state.pages.land_pattern != state.pages.drawing
                                    && state.pages.drawing > 0
                                {
                                    format!(
                                        "page {} or {}",
                                        state.pages.drawing, state.pages.land_pattern
                                    )
                                } else {
                                    format!("page {page}")
                                };
                                state.note = if state.family.is_some() {
                                    format!(
                                        "What you read off the drawing or land pattern is not printed on {where_pages} ({told}). Read the values again, as printed.",
                                    )
                                } else {
                                    format!(
                                        "What you gave as stated by the land pattern is not printed on page {page} ({told}). Read the values off the land pattern again, as printed.",
                                    )
                                };
                                ask(&mut state, "values", Phase::Values)
                            } else {
                                make_or_compare(&mut state)
                            }
                        } else {
                            state.on_page = if state.unchecked.is_empty() {
                                "found"
                            } else {
                                "no-text"
                            }
                            .into();
                            make_or_compare(&mut state)
                        }
                    }
                }
                ("values-check", refusal) => {
                    values::checked(&mut state, refusal.as_ref().map(|r| r.message.as_str()))
                }
                // The pin modes take their own refusals: the engine's words
                // go back to the model.
                (what, refusal) if what.starts_with("mode-") => {
                    modes::replied(&mut state, what, &view, refusal.map(|r| r.message))
                }
                // A failed page read falls back to the choices card as-is.
                ("match-page", Some(_)) => ask(&mut state, "choose", Phase::Choosing),
                (what, Some(refusal)) => {
                    let stage = stage_of(state.phase);
                    failed(
                        &mut state,
                        stage,
                        &format!("The {what} step was refused: {}", refusal.message),
                    )
                }
                ("outline", None) => {
                    // One order whatever order the replies came in.
                    let at = entry.sheet as usize;
                    if state.outlines.len() < state.sheets.len() {
                        state.outlines.resize(state.sheets.len(), String::new());
                    }
                    if let Some(slot) = state.outlines.get_mut(at) {
                        *slot = handle;
                    }
                    if state.open.iter().any(|o| o.what == "outline") {
                        Vec::new()
                    } else {
                        state.attempt = 1;
                        state.note.clear();
                        ask(&mut state, "pages", Phase::Pages)
                    }
                }
                ("read", None) => {
                    state.text = handle;
                    if state.pages.has_separate_ordering_doc() {
                        ask(&mut state, "read-ordering", Phase::Reading)
                    } else {
                        if !cut && state.pages.ordering > 0 && !view.is_empty() {
                            #[derive(Default, Deserialize)]
                            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                            struct Text {
                                #[serde(rename = "/text", default)]
                                text: String,
                            }
                            if let Ok(read_text) =
                                crate::decoded::<Text>(&view, "the engine's reply")
                                && let publish::EarlyOrderingCheck::Inadmissible { page, reason } =
                                    publish::check_early_ordering_admissibility(
                                        &state,
                                        &read_text.text,
                                    )
                            {
                                let reqs =
                                    publish::start_early_ordering_check(&mut state, page, reason);
                                state.open.sort_by_key(|o| o.id);
                                return Ok((state, reqs));
                            }
                        }
                        state.attempt = 1;
                        state.note.clear();
                        ask(&mut state, "package", Phase::Package)
                    }
                }
                ("read-ordering", None) => {
                    if !cut && state.pages.ordering > 0 && !view.is_empty() {
                        #[derive(Default, Deserialize)]
                        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                        struct Text {
                            #[serde(rename = "/text", default)]
                            text: String,
                        }
                        if let Ok(read_text) = crate::decoded::<Text>(&view, "the engine's reply") {
                            state.marking.order_table = rules::sections(&read_text.text)
                                .get(&state.pages.ordering)
                                .and_then(|page| marking::order_row(page, part_number(&state.part)))
                                .is_some();
                            if let publish::EarlyOrderingCheck::Inadmissible { page, reason } =
                                publish::check_early_ordering_admissibility(&state, &read_text.text)
                            {
                                let reqs =
                                    publish::start_early_ordering_check(&mut state, page, reason);
                                state.open.sort_by_key(|o| o.id);
                                return Ok((state, reqs));
                            }
                        }
                    }
                    state.attempt = 1;
                    state.note.clear();
                    ask(&mut state, "package", Phase::Package)
                }
                ("verify", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Text {
                        #[serde(rename = "/text", default)]
                        text: String,
                    }
                    let text: Text = crate::decoded(&view, "the engine's reply")?;
                    let sections = rules::sections(&text.text);
                    if !state.pages.has_separate_ordering_doc() {
                        state.marking.order_table = !cut
                            && state.pages.ordering > 0
                            && sections
                                .get(&state.pages.ordering)
                                .and_then(|page| marking::order_row(page, part_number(&state.part)))
                                .is_some();
                    }
                    let found = written(&text.text, &state.code);
                    // Text too long for one look, drawings without text, or a
                    // sparse drawing page on a vision-capable host cannot bear
                    // a picture-only package code out by text search alone.
                    let sparse_for_vision = state.host_vision && {
                        let drawing_sparse = state.pages.drawing > 0
                            && sections
                                .get(&state.pages.drawing)
                                .is_none_or(|p| non_marker_chars(p) < SPARSE_PAGE_CHARS);
                        let any_cited_sparse = !sections.is_empty()
                            && sections
                                .values()
                                .any(|p| non_marker_chars(p) < SPARSE_PAGE_CHARS);
                        drawing_sparse || any_cited_sparse
                    };
                    let blind = cut || !searchable(&text.text) || sparse_for_vision;
                    if !found && !blind {
                        // The code is not on the pages it was read from.
                        let limit = state.attempts_code;
                        let why = format!(
                            "\"{}\" is not written on the pages given; give the package's code as the datasheet writes it.",
                            state.code
                        );
                        state.code.clear();
                        refused(&mut state, "package", Phase::Package, limit, why)
                    } else {
                        // A text too long for one look, sparse drawing text, or
                        // image-only pages leave the code unverified, and say so.
                        let status = if found {
                            Status::Settled
                        } else {
                            Status::Unverified
                        };
                        let has_text = searchable(&text.text);
                        let unverified_note = match (found, cut, has_text) {
                            (true, _, _) => "",
                            (false, true, _) => "the pages' text was too long to search whole",
                            (false, false, true) => {
                                "the pages have sparse searchable text and the package code was not printed in text; requires visual confirmation"
                            }
                            (false, false, false) => {
                                "the pages are drawings with no text to search"
                            }
                        };
                        if !found {
                            state.flag(
                                "package.code_unverified",
                                None,
                                format!(
                                    "Package code \"{}\" could not be verified in extracted text on pages {} ({unverified_note}).",
                                    state.code,
                                    pages_to_read(&state.pages)
                                ),
                            );
                        }
                        let mut settled = decision(
                            "package/code",
                            KIND_CODE,
                            format!("Which package has {}?", state.part),
                            answer(
                                &state.code,
                                "model",
                                format!("Read from pages {}.", pages_to_read(&state.pages)),
                                vec![verified("written-on-page", found, unverified_note)],
                                if found {
                                    Confidence::High
                                } else {
                                    Confidence::Low
                                },
                            ),
                            status,
                        );
                        // Its page, for the review: the drawing it was read off.
                        settled.candidates = vec![Candidate {
                            value: state.code.clone(),
                            title: state.code.clone(),
                            evidence: vec![Evidence {
                                source: Source::Document,
                                reference: state.pages.document.clone(),
                                page: state.pages.drawing,
                                location: "package drawing".into(),
                                quote: state.code.clone(),
                            }],
                        }];
                        state.drawing_read = !forms::is_unread_form(&state.form)
                            && (found
                                || !blind
                                || state.terminals > 0
                                || !state.pitch.is_empty()
                                || !state.form.is_empty()
                                || !state.mounting.is_empty());
                        let mut requests = vec![Request::Record {
                            decisions: vec![settled],
                        }];
                        requests.extend(start_matching(&mut state));
                        requests
                    }
                }
                ("form-check", refusal) => {
                    if state.form.is_empty() {
                        #[derive(Default, Deserialize)]
                        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                        struct AllForms {
                            #[serde(rename = "/forms", default)]
                            forms: BTreeMap<String, forms::Family>,
                        }
                        let mut gens: Vec<String> = match refusal {
                            None if !cut => {
                                crate::decoded::<AllForms>(&view, "the bundle's forms")?
                                    .forms
                                    .into_values()
                                    .flat_map(|f| f.compatible_generators())
                                    .collect()
                            }
                            _ => Vec::new(),
                        };
                        gens.sort();
                        gens.dedup();
                        state.form_generators = Some(gens);
                        state.form_constraints.clear();
                    } else {
                        let (resolved, constraints) = match refusal {
                            None if !cut => {
                                crate::decoded::<forms::FormCheck>(&view, "the bundle's forms")?
                                    .resolve()
                            }
                            _ => (Vec::new(), BTreeMap::new()),
                        };
                        state.form_generators = Some(resolved);
                        state.form_constraints = constraints;
                    }
                    ask(&mut state, "match", Phase::Matching)
                }
                ("match", None) | ("match-page", None) => {
                    let paging = entry.what == "match-page";
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Matched {
                        #[serde(rename = "/presets/0/why", default)]
                        first_why: String,
                        #[serde(rename = "/presets/*/fits", default)]
                        fits: Vec<bool>,
                        #[serde(rename = "/presets/*/generator", default)]
                        generators: Vec<String>,
                        #[serde(rename = "/presets/*/preset", default)]
                        presets: Vec<String>,
                        #[serde(rename = "/near/*/generator", default)]
                        near_generators: Vec<String>,
                        #[serde(rename = "/near/*/preset", default)]
                        near_presets: Vec<String>,
                        #[serde(rename = "/near/*/misses", default)]
                        near_misses: Vec<Vec<String>>,
                    }
                    let matched: Matched = crate::decoded(&view, "the engine's reply")?;
                    // A list that was cut, or columns that do not pair up,
                    // decide nothing.
                    let whole = !cut
                        && matched.fits.len() == matched.generators.len()
                        && matched.fits.len() == matched.presets.len();
                    // The near fits, when no preset fits: each column the same length.
                    let near_whole = matched.near_generators.len() == matched.near_presets.len()
                        && matched.near_generators.len() == matched.near_misses.len();
                    let allowed = state.form_generators.as_deref();
                    let named_match = forms::is_named_match(&matched.first_why);
                    state.choices_named = named_match;
                    // Keep only the current page of CHOICES_SHOWN presets in
                    // state; further pages are read from `match_handle` on
                    // demand, so state stays bounded regardless of catalog size.
                    if !paging {
                        state.choice_page = 0;
                        state.match_handle = handle;
                    }
                    let from = (state.choice_page as usize).saturating_mul(CHOICES_SHOWN);
                    state.near.clear();
                    let all_fits: Vec<Choice> = if whole {
                        matched
                            .fits
                            .iter()
                            .zip(matched.generators.into_iter().zip(matched.presets))
                            .filter(|(fits, (generator, _))| {
                                **fits
                                    && forms::allows_candidate(
                                        &state.form,
                                        allowed,
                                        named_match,
                                        generator,
                                    )
                            })
                            .map(|(_, (generator, preset))| Choice { generator, preset })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let near_all: Vec<(Choice, String)> =
                        if whole && near_whole && all_fits.is_empty() {
                            matched
                                .near_generators
                                .into_iter()
                                .zip(matched.near_presets)
                                .zip(matched.near_misses)
                                .filter(|((generator, _), _)| {
                                    forms::allows_candidate(
                                        &state.form,
                                        allowed,
                                        named_match,
                                        generator,
                                    )
                                })
                                .map(|((generator, preset), misses)| {
                                    (Choice { generator, preset }, misses.join(", "))
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                    state.choices_total = all_fits.len() as u32;
                    state.choices = all_fits
                        .into_iter()
                        .skip(from)
                        .take(CHOICES_SHOWN)
                        .collect();
                    let hybrid_needs_confirm = hybrid_mounting_unconfirmed(&state);
                    match (whole, state.choices_total) {
                        (false, _) => decided(
                            &mut state,
                            FROM_DRAWING,
                            "check:library.match_generators",
                            "The presets could not be read whole, so none is taken.".into(),
                            Confidence::Low,
                        ),
                        // Presets the code names that miss one value:
                        // offered beside the drawing, which is recommended.
                        (true, 0) if !near_all.is_empty() => {
                            state.choices_total = near_all.len() as u32;
                            let (choices, misses) =
                                near_all.into_iter().skip(from).take(CHOICES_SHOWN).unzip();
                            state.choices = choices;
                            state.near = misses;
                            ask(&mut state, "choose", Phase::Choosing)
                        }
                        (true, 0) => {
                            let why = if state
                                .form_generators
                                .as_deref()
                                .is_some_and(<[String]>::is_empty)
                            {
                                "No shipped generator preset supports this package form.".into()
                            } else if state.code_none {
                                format!(
                                    "No preset compatible with this package's form and mounting leads the part number {}, and the pages print no package code.",
                                    part_number(&state.part)
                                )
                            } else {
                                "No preset carries this package's code with a compatible form, mounting style, terminal count and pitch.".into()
                            };
                            decided(
                                &mut state,
                                FROM_DRAWING,
                                "check:library.match_generators",
                                why,
                                Confidence::Medium,
                            )
                        }
                        (true, 1) if !paging && !hybrid_needs_confirm => {
                            let choice = state.choices[0].value();
                            let (why, confidence) = if state.code_none {
                                (
                                    format!(
                                        "One preset's declared name leads the part number {}; it is held to the drawing's values next.",
                                        part_number(&state.part)
                                    ),
                                    Confidence::Medium,
                                )
                            } else {
                                (
                                    "One preset carries this package's code with its terminal count and pitch."
                                        .into(),
                                    Confidence::High,
                                )
                            };
                            decided(
                                &mut state,
                                &choice,
                                "check:library.match_generators",
                                why,
                                confidence,
                            )
                        }
                        _ => ask(&mut state, "choose", Phase::Choosing),
                    }
                }
                // The family that makes the form, from the bundle's forms.
                ("forms", refusal) => {
                    let family = match refusal {
                        None if !cut => crate::decoded::<BTreeMap<String, Option<forms::Family>>>(
                            &view,
                            "the bundle's forms",
                        )?
                        .into_values()
                        .next()
                        .flatten(),
                        _ => None,
                    };
                    match family {
                        Some(family) if !family.generator.is_empty() => {
                            let why = pins::cut(format!(
                                "No preset makes the package {}; the drawing shows the form {}, which the generator {} makes with no preset (data/maps/forms.json).",
                                state.code, state.form, family.generator
                            ));
                            let settled = family_decision(
                                &state,
                                Some(answer(
                                    &family.generator,
                                    "rule:forms",
                                    why,
                                    Vec::new(),
                                    Confidence::Medium,
                                )),
                                Status::Settled,
                            );
                            state.generator = family.generator.clone();
                            state.preset.clear();
                            state.family = Some(family);
                            let mut requests = vec![Request::Record {
                                decisions: vec![settled],
                            }];
                            requests.extend(ask(&mut state, "describe", Phase::Describing));
                            requests
                        }
                        _ if state.drawing_read && !forms::is_unread_form(&state.form) => {
                            custom_pkg::start(&mut state)
                        }
                        _ => {
                            let reason = forms::diagnose_unmade(&state.form, state.drawing_read);
                            unmade_from_drawing(&mut state, reason)
                        }
                    }
                }
                ("describe", None) => {
                    state.described = handle;
                    let desc = described(&view, !state.preset.is_empty())?;
                    if !state.preset.is_empty()
                        && let Some((key, expected, actual)) = forms::preset_contradiction(
                            &state.form_constraints,
                            &desc.preset_params,
                            &desc.param_defaults,
                        )
                    {
                        let rejected_preset = core::mem::take(&mut state.preset);
                        let rejected_gen = core::mem::take(&mut state.generator);
                        state.form_generators = Some(Vec::new());
                        state.form_constraints.clear();
                        state.form_diagnostic = "unsupported_package_form".into();
                        let why = format!(
                            "unsupported_package_form: preset {rejected_preset} ({rejected_gen}) has {key}={actual}, contradicting form {} (requires {key}={expected})",
                            state.form,
                        );
                        let summary =
                            cut_to(&format!("{}: {why}.", state.part), limits::NAME_BYTES);
                        let mut requests = vec![Request::Record {
                            decisions: vec![
                                generator_decision(&state, None, Status::Open),
                                family_decision(&state, None, Status::Open),
                            ],
                        }];
                        let res = result(&state, PATH_FROM_DRAWING, FROM_DRAWING, "");
                        requests.extend(end(
                            &mut state,
                            Phase::Done,
                            Outcome::Partial,
                            summary,
                            res,
                        ));
                        requests
                    } else {
                        state.form_constraints.clear();
                        state.param_list = desc.list;
                        state.lengths = desc.lengths;
                        state.preset_lengths = desc.own;
                        ask(&mut state, "values-pages", Phase::Describing)
                    }
                }
                ("values-pages", refusal) => {
                    // Without them, the pages the package was read off.
                    state.values_text = if refusal.is_none() {
                        handle
                    } else {
                        String::new()
                    };
                    state.attempt = 1;
                    state.note.clear();
                    ask(&mut state, "values", Phase::Values)
                }
                ("make", None) => {
                    // The generator took the values: what it made, and its
                    // footprint, for the comparison with the land pattern.
                    let closed = close_values(&mut state);
                    state.made_params = core::mem::take(&mut state.asked_params);
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Made {
                        #[serde(default)]
                        id: u64,
                        #[serde(default)]
                        kind: String,
                        #[serde(default)]
                        revision: u64,
                    }
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Report {
                        #[serde(rename = "/outcome/report/root", default)]
                        root: Made,
                        #[serde(rename = "/outcome/report/revisions", default)]
                        revisions: Vec<Made>,
                    }
                    let report: Report = crate::decoded(&view, "the engine's reply")?;
                    state.root_id = report.root.id;
                    state.root_revision = report.root.revision;
                    if let Some(package) =
                        report.revisions.iter().find(|made| made.kind == "package")
                    {
                        state.package_id = package.id;
                        state.package_revision = package.revision;
                    }
                    let next = match report
                        .revisions
                        .iter()
                        .find(|made| made.kind == "footprint")
                    {
                        Some(footprint) => {
                            state.footprint_id = footprint.id;
                            state.footprint_revision = footprint.revision;
                            if state.values.is_empty() {
                                // The preset's or the person's values: no
                                // answer states what the land pattern
                                // says, so there is nothing to hold the
                                // lands to.
                                made(
                                    &mut state,
                                    "unchecked",
                                    false,
                                    "no values were read off the land pattern to hold the lands to",
                                )
                            } else {
                                ask(&mut state, "lands", Phase::Comparing)
                            }
                        }
                        None => made(
                            &mut state,
                            "unchecked",
                            false,
                            "the generator's report names no footprint to compare",
                        ),
                    };
                    let mut requests = closed;
                    requests.extend(next);
                    requests
                }
                ("lands", None) => {
                    #[derive(Default, Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Reply {
                        #[serde(rename = "/ok", default)]
                        ok: bool,
                        #[serde(rename = "/rows/*/ok", default)]
                        oks: Vec<bool>,
                        #[serde(rename = "/rows/*/words", default)]
                        words: Vec<String>,
                        #[serde(rename = "/rows/*/what", default)]
                        whats: Vec<String>,
                        #[serde(rename = "/rows/*/built", default)]
                        builts: Vec<String>,
                        #[serde(rename = "/rows/*/stated", default)]
                        stateds: Vec<String>,
                    }
                    let compared: Reply = crate::decoded(&view, "the engine's reply")?;
                    let differing: Vec<&str> = compared
                        .oks
                        .iter()
                        .zip(&compared.words)
                        .filter(|(ok, _)| !**ok)
                        .map(|(_, words)| words.as_str())
                        .collect();
                    let told = differing.join("; ");
                    if compared.oks.is_empty() {
                        // Nothing stated holds nothing: the lands are
                        // unchecked, and the person is asked.
                        made(
                            &mut state,
                            "unchecked",
                            false,
                            "the land pattern's page stated no value to hold the lands to",
                        )
                    } else if compared.ok {
                        made(&mut state, "match", true, "")
                    } else if state.preset_only || !state.person_params.is_empty() {
                        // The person chose these values on the values card
                        // (the preset's own, or their own): the choice stands,
                        // with the mismatch recorded.
                        made(&mut state, "mismatch", false, &told)
                    } else if state.ask_lands {
                        // The person sees what differs beside the land
                        // pattern's page, and says which stands.
                        let rows: Vec<Compared<'_>> = compared
                            .oks
                            .iter()
                            .enumerate()
                            .map(|(at, ok)| Compared {
                                what: nth(&compared.whats, at),
                                built: nth(&compared.builts, at),
                                stated: nth(&compared.stateds, at),
                                ok: *ok,
                            })
                            .collect();
                        let shown = differ_data(&state, &rows);
                        state.note = told;
                        // An 'apply' round that ends with the same difference made
                        // no progress, and the rounds are counted like the
                        // model's attempts: then the item is not offered again;
                        // the person chooses the values themselves on the
                        // values card (the preset's, their own, or none).
                        if state.applied > 0
                            && (shown == state.differ_applied
                                || state.applied >= state.attempts_values)
                        {
                            state.note = format!(
                                "Applying the drawing's values made the lands again and they still differ: {}.",
                                state.note
                            );
                            ask(&mut state, "values-ask", Phase::Asking)
                        } else {
                            state.differ = shown;
                            ask(&mut state, "differ", Phase::Asking)
                        }
                    } else if state.attempt < state.attempts_values {
                        // Back to the model with what differs; the part is
                        // made again in place.
                        let limit = state.attempts_values;
                        refused(
                            &mut state,
                            "values",
                            Phase::Values,
                            limit,
                            format!(
                                "The lands the generator made are not what the land pattern states: {told}. Give the generator's parameters that set them, or correct what you read off the land pattern."
                            ),
                        )
                    } else {
                        made(&mut state, "mismatch", false, &told)
                    }
                }
                _ => Vec::new(),
            };
            (state, requests)
        }
        (
            Some(mut state),
            Event::Model {
                id,
                answers,
                handles,
                refusals,
                usage,
                samples,
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            state.tokens += usage.output_tokens;
            let said = refusals
                .first()
                .map(|refusal| refusal.message.clone())
                .unwrap_or_else(|| "The model gave no answer.".into());
            let requests = match entry.what.as_str() {
                "pages" => {
                    #[derive(Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct FunctionTableIn {
                        #[serde(default)]
                        document: Option<String>,
                        page: u32,
                    }
                    #[derive(Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Found {
                        document: String,
                        pin_table: u32,
                        #[serde(default)]
                        pin_table_last: Option<u32>,
                        drawing: u32,
                        #[serde(default)]
                        land_pattern: Option<u32>,
                        #[serde(default)]
                        ordering: Option<u32>,
                        #[serde(default)]
                        ordering_document: Option<String>,
                        #[serde(default)]
                        function_tables: Vec<FunctionTableIn>,
                        #[serde(default)]
                        modes: Vec<u32>,
                        #[serde(default)]
                        ratings: Vec<u32>,
                        #[serde(default)]
                        reference_circuit: u32,
                        #[serde(default)]
                        description: Option<String>,
                    }
                    let found = answers
                        .first()
                        .and_then(|text| codec::read::<Found>(text.as_bytes(), limit).ok());
                    let limit = state.attempts_pages;
                    match found {
                        None => refused(&mut state, "pages", Phase::Pages, limit, said),
                        Some(found) => {
                            // One document given: it is the one, whatever title
                            // the model wrote (a local model gave the datasheet's
                            // heading three times over). The pages are still held
                            // to its page count.
                            let document = match state.sheets.as_slice() {
                                [only] => only.title.clone(),
                                _ => found.document,
                            };
                            let document_name = document.clone();
                            let ordering = found.ordering.unwrap_or(0);
                            let ordering_document = found
                                .ordering_document
                                .as_deref()
                                .map(str::trim)
                                .filter(|doc| {
                                    ordering > 0 && !doc.is_empty() && *doc != document_name
                                })
                                .map(ToString::to_string)
                                .unwrap_or_default();
                            let pages = Pages {
                                document,
                                pin_table: found.pin_table,
                                reference_circuit: found.reference_circuit,
                                ratings: {
                                    let mut ratings = found.ratings;
                                    ratings.sort_unstable();
                                    ratings.dedup();
                                    ratings
                                },
                                // A last page that is the first says nothing more.
                                pin_table_last: found
                                    .pin_table_last
                                    .filter(|last| *last != found.pin_table)
                                    .unwrap_or(0),
                                drawing: found.drawing,
                                land_pattern: found.land_pattern.unwrap_or(0),
                                ordering,
                                ordering_document,
                                function_tables: found
                                    .function_tables
                                    .iter()
                                    .map(|t| FunctionTable {
                                        document: t
                                            .document
                                            .clone()
                                            .unwrap_or_else(|| document_name.clone()),
                                        page: t.page,
                                    })
                                    .collect(),
                                modes: {
                                    let mut modes = found.modes;
                                    modes.sort_unstable();
                                    modes.dedup();
                                    modes
                                },
                            };
                            // The rule: each page is a page of a document
                            // that was given.
                            let count = state
                                .sheets
                                .iter()
                                .find(|sheet| sheet.title == pages.document)
                                .map(|sheet| sheet.pages);
                            let within = |page: u32| count.is_some_and(|count| page <= count);
                            let problem = match count {
                                None => Some(format!(
                                    "\"{}\" is not one of the documents given; answer with one of their titles exactly: {}.",
                                    pages.document,
                                    state
                                        .sheets
                                        .iter()
                                        .map(|sheet| sheet.title.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )),
                                Some(count) => [
                                    ("pin_table", pages.pin_table, true),
                                    ("pin_table_last", pages.pin_table_last, false),
                                    ("drawing", pages.drawing, true),
                                    ("land_pattern", pages.land_pattern, false),
                                    (
                                        "ordering",
                                        if pages.has_separate_ordering_doc() {
                                            0
                                        } else {
                                            pages.ordering
                                        },
                                        false,
                                    ),
                                    ("reference_circuit", pages.reference_circuit, false),
                                ]
                                .into_iter()
                                .chain(
                                    pages
                                        .ratings
                                        .iter()
                                        .map(|page| ("a ratings page", *page, true)),
                                )
                                .chain(pages.modes.iter().map(|page| ("a modes page", *page, true)))
                                .find(|(_, page, needed)| !within(*page) || (*needed && *page == 0))
                                .map(|(name, page, _)| {
                                    format!(
                                        "{name} is page {page}; {} has pages 1 to {count}.",
                                        pages.document
                                    )
                                }),
                            };
                            // Validate ordering page against `ordering_document` when separate.
                            let problem = problem.or_else(|| {
                                if !pages.has_separate_ordering_doc() {
                                    return None;
                                }
                                let ord_doc = pages.ordering_doc();
                                let ord_count = state
                                    .sheets
                                    .iter()
                                    .find(|sheet| sheet.title == ord_doc)
                                    .map(|sheet| sheet.pages);
                                match ord_count {
                                    None => Some(format!(
                                        "The ordering table's document \"{ord_doc}\" is not one of the documents given."
                                    )),
                                    Some(c) if pages.ordering == 0 || pages.ordering > c => {
                                        Some(format!(
                                            "ordering is page {}; {ord_doc} has pages 1 to {c}.",
                                            pages.ordering
                                        ))
                                    }
                                    Some(_) => None,
                                }
                            });
                            // The pin table's pages run forward, and not past
                            // what one read takes.
                            let problem = problem.or_else(|| {
                                if pages.ratings.len() > 3 {
                                    return Some("Give at most three pages of electrical ratings.".into());
                                }
                                let (first, last) = (pages.pin_table, pages.pin_table_last);
                                if last == 0 {
                                    None
                                } else if last < first {
                                    Some(format!(
                                        "pin_table_last is page {last}, before the pin table's first page {first}; give the last page the table runs onto, or leave it out."
                                    ))
                                } else if last - first + 1 > MAX_PIN_TABLE_PAGES {
                                    Some(format!(
                                        "The pin table runs from page {first} to {last}, more than {MAX_PIN_TABLE_PAGES} pages; give the pages of the pin table alone."
                                    ))
                                } else {
                                    None
                                }
                            });
                            // Each function table a page of a document given.
                            let problem = problem.or_else(|| {
                                pages.function_tables.iter().find_map(|table| {
                                    let count = state
                                        .sheets
                                        .iter()
                                        .find(|sheet| sheet.title == table.document)
                                        .map(|sheet| sheet.pages);
                                    match count {
                                        None => Some(format!(
                                            "The function table's document \"{}\" is not one of the documents given.",
                                            table.document
                                        )),
                                        Some(count) if table.page == 0 || table.page > count => Some(format!(
                                            "A function table is page {}; {} has pages 1 to {count}.",
                                            table.page, table.document
                                        )),
                                        Some(_) => None,
                                    }
                                })
                            });
                            match problem {
                                Some(why) => refused(&mut state, "pages", Phase::Pages, limit, why),
                                None => {
                                    state.pages = pages;
                                    if let Some(desc) =
                                        found.description.as_deref().and_then(clean_description)
                                    {
                                        state.description = desc;
                                    }
                                    let settled = decision(
                                        "pages",
                                        KIND_PAGES,
                                        format!(
                                            "Which pages of the datasheet hold what {} needs?",
                                            state.part
                                        ),
                                        answer(
                                            &json(&state.pages),
                                            "model",
                                            "Found in the datasheets' outlines.".into(),
                                            vec![verified("page-in-document", true, "")],
                                            Confidence::Medium,
                                        ),
                                        Status::Settled,
                                    );
                                    let mut requests = vec![Request::Record {
                                        decisions: vec![settled],
                                    }];
                                    requests.extend(ask(&mut state, "read", Phase::Reading));
                                    requests
                                }
                            }
                        }
                    }
                }
                "package" => {
                    #[derive(Deserialize)]
                    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                    struct Package {
                        code: String,
                        // Left out (or null) when the pages shown do not state
                        // it: the made package's count is taken later.
                        #[serde(default)]
                        terminals: Option<u32>,
                        #[serde(default)]
                        pitch: String,
                        #[serde(default)]
                        form: String,
                        #[serde(default)]
                        mounting: String,
                        #[serde(default)]
                        custom_package: bool,
                    }
                    let package = answers
                        .first()
                        .and_then(|text| codec::read::<Package>(text.as_bytes(), limit).ok());
                    if let Some(package) = &package {
                        state.form = forms::normalize_form(&package.form);
                        state.mounting = forms::normalize_mounting(&package.mounting);
                        state.custom_requested = package.custom_package;
                        state.form_generators = None;
                        state.form_constraints.clear();
                        state.form_diagnostic.clear();
                    }
                    let limit = state.attempts_code;
                    match package {
                        // A 0 is no count: a guess in place of "not stated".
                        Some(package) if package.terminals == Some(0) => refused(
                            &mut state,
                            "package",
                            Phase::Package,
                            limit,
                            "0 is not a number of terminals. Leave `terminals` out when these pages do not state it; the pin table is read later.".into(),
                        ),
                        Some(package) if package.pitch.trim().len() > MAX_LENGTH_TEXT => refused(
                            &mut state,
                            "package",
                            Phase::Package,
                            limit,
                            "Give the pitch as a number with its unit, for example 0.95mm.".into(),
                        ),
                        // Hybrid SMT/through-hole/mixed families (tactile switches,
                        // connectors, headers, etc.) require explicit `mounting` evidence
                        // from the drawing before matching presets.
                        Some(_)
                            if state.mounting.is_empty()
                                && !state.custom_requested
                                && forms::is_hybrid_mounting_form(&state.form) =>
                        {
                            let why = format!(
                                "The form \"{}\" exists in surface-mount, through-hole, and mixed variants. Give `mounting` explicitly from the drawing (\"surface_mount\", \"through_hole\", or \"mixed\").",
                                state.form
                            );
                            refused(&mut state, "package", Phase::Package, limit, why)
                        }
                        // No package code printed: said so, unverified (the
                        // page cannot show an absence), and the generator is
                        // found by the part number.
                        Some(package) if package.code.trim().eq_ignore_ascii_case(NO_CODE) => {
                            state.code = NO_CODE.into();
                            state.code_none = true;
                            state.terminals = package.terminals.unwrap_or(0);
                            state.pitch = package.pitch.trim().to_string();
                            let mut none = decision(
                                "package/code",
                                KIND_CODE,
                                format!("Which package has {}?", state.part),
                                answer(
                                    NO_CODE,
                                    "model",
                                    format!(
                                        "Pages {} print no package code; the generator is found by the part number.",
                                        pages_to_read(&state.pages)
                                    ),
                                    vec![verified(
                                        "written-on-page",
                                        false,
                                        "the pages print no package code, which no page can show",
                                    )],
                                    Confidence::Low,
                                ),
                                Status::Unverified,
                            );
                            none.candidates = vec![Candidate {
                                value: NO_CODE.into(),
                                title: "No package code printed".into(),
                                evidence: vec![Evidence {
                                    source: Source::Document,
                                    reference: state.pages.document.clone(),
                                    page: state.pages.drawing,
                                    location: "package drawing".into(),
                                    quote: String::new(),
                                }],
                            }];
                            state.drawing_read = !forms::is_unread_form(&state.form)
                                && (state.terminals > 0
                                    || !state.pitch.is_empty()
                                    || !state.form.is_empty()
                                    || !state.mounting.is_empty());
                            let mut requests = vec![Request::Record {
                                decisions: vec![none],
                            }];
                            requests.extend(start_matching(&mut state));
                            requests
                        }
                        Some(package) if !package.code.trim().is_empty() => {
                            state.code = package.code.trim().to_string();
                            state.terminals = package.terminals.unwrap_or(0);
                            state.pitch = package.pitch.trim().to_string();
                            ask(&mut state, "verify", Phase::Verifying)
                        }
                        _ => refused(&mut state, "package", Phase::Package, limit, said),
                    }
                }
                what if what.starts_with("custom-") => {
                    custom_pkg::modelled(&mut state, what, &handles, said)
                }
                what if what.starts_with("mark-") => {
                    marking::modelled(&mut state, what, &answers, said)
                }
                "rules" => rules::modelled(&mut state, &answers, &handles, said),
                what if what.starts_with("ratings-") => {
                    ratings::modelled(&mut state, &answers, said)
                }
                what if what.starts_with("blueprint-") => {
                    blueprints::modelled(&mut state, &answers, said)
                }
                "pub-maker-read" => publish::maker_modelled(&mut state, &answers, said),
                "dev-read" => devmodes::modelled(&mut state, &answers, &handles, said),
                "pin-vote" => pins::voted(&mut state, &answers, &handles, usage, &samples),
                "pins" => match pins::counted_answer(&mut state, &answers) {
                    // No rows past the first chunk: the table has ended.
                    Some(text) if pins::past_the_end(&state, text) => {
                        ask(&mut state, "pin-count", Phase::PinCount)
                    }
                    Some(text) => match pins::edit_params(&state, text) {
                        // The rows make an edit the wire cannot carry: fewer
                        // rows a chunk.
                        Ok(edit) if edit.params.len() > pins::EDIT_BYTES => pins::too_large(
                            &mut state,
                            "makes an edit larger than a request carries",
                        ),
                        Ok(pins::Edited {
                            params,
                            pin_bytes,
                            kept,
                            more,
                            pending_peripherals,
                            decoration_notes,
                            mut seen,
                        }) => {
                            pins::measured(&mut state, text.len(), pin_bytes, seen.len());
                            let handle = handles.first().cloned().unwrap_or_default();
                            // Defer large or multi-part edits to `pin-reread` so State
                            // never holds both `chunk_rows` and a large `pin_edit` at once.
                            state.pin_edit = if more > 0
                                || (!handle.is_empty() && params.len() > pins::INLINE_EDIT_BYTES)
                            {
                                String::new()
                            } else {
                                params
                            };
                            state.pin_answer = handle.clone();
                            state.peripherals_pending = pending_peripherals;
                            state.pin_more_sent = 0;
                            state.pin_kept = kept;
                            state.pin_more = more;
                            state.after_next = pins::row_words(seen.last());
                            for (pin, msg) in decoration_notes {
                                state.flag("pin.decoration_ambiguous", Some(pin), msg);
                            }
                            if !handle.is_empty() {
                                pins::strip_for_cite(&mut seen);
                            }
                            if !state.pin_images.is_empty() {
                                state.pin_page_image_read = true;
                            }
                            state.chunk_rows = seen;
                            ask(&mut state, "pin-cite", Phase::PinCite)
                        }
                        Err(why) => pins::refused(&mut state, why),
                    },
                    // An answer too large for the event: the same rows in
                    // halves, down to one.
                    None if !handles.is_empty() => {
                        pins::too_large(&mut state, "is larger than an answer the run can read")
                    }
                    None => pins::refused(&mut state, said),
                },
                "values" => {
                    match handles.first() {
                        // The answer fits its schema; the generator's own
                        // rules are its first check.
                        Some(handle) => {
                            state.values = handle.clone();
                            ask(&mut state, "params", Phase::Making)
                        }
                        None => {
                            state.values_by_generator = false;
                            values_refused(&mut state, said)
                        }
                    }
                }
                what if what.starts_with("mode-") => {
                    modes::modeled(&mut state, &answers, &handles, said, limit)
                }
                _ => Vec::new(),
            };
            (state, requests)
        }
        (
            Some(mut state),
            Event::Answer {
                id,
                action,
                values,
                actor,
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            let by = respondent(&actor);
            if entry.what == "mark-check" {
                let requests = marking::answered_by(&mut state, &action, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "mark-confirm" {
                #[derive(Default, Deserialize)]
                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                struct Chosen {
                    #[serde(default)]
                    value: String,
                }
                let chosen: Chosen = crate::decoded(&values, "the respondent's answer")?;
                let requests = marking::confirmed_by(&mut state, &chosen.value, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "pub-maker-name" {
                let requests = publish::named_by(&mut state, &action, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "drafts-ask" {
                #[derive(Default, Deserialize)]
                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                struct Chosen {
                    #[serde(default)]
                    value: String,
                }
                let chosen: Chosen = crate::decoded(&values, "the respondent's answer")?;
                let mut decided = pins::drafts_decision(&state);
                decided.answer = Some(answer(
                    &chosen.value,
                    by,
                    format!("Chosen by {}.", actor_phrase(by)),
                    Vec::new(),
                    Confidence::High,
                ));
                decided.status = Status::Settled;
                state.asking = None;
                let mut requests = vec![Request::Record {
                    decisions: vec![decided],
                }];
                match chosen.value.as_str() {
                    pins::DRAFTS_DISCARD => {
                        requests.extend(ask(&mut state, "drafts-discard", Phase::PinPreview));
                    }
                    // On with the drafts as drafted: the pins next.
                    pins::DRAFTS_CONTINUE => {
                        requests.extend(ask(&mut state, "pin-preview", Phase::PinPreview));
                    }
                    // Stop: what this run drafted beside theirs is dropped
                    // again, then the run ends.
                    _ if !state.drafts_created.is_empty() => {
                        requests.extend(ask(&mut state, "drafts-undo", Phase::PinPreview));
                    }
                    _ => {
                        let summary = pins::cut(format!(
                            "Stopped: {} has drafts, kept as they are.",
                            state.part
                        ));
                        let result = result(&state, "", "", "");
                        requests.extend(end(
                            &mut state,
                            Phase::Cancelled,
                            Outcome::Cancelled,
                            summary,
                            result,
                        ));
                    }
                }
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what.starts_with("blueprint-") {
                let requests =
                    blueprints::answered_by(&mut state, &entry.what, &action, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what.starts_with("pub-") {
                let requests = publish::answered_by(&mut state, &entry.what, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "values-ask" {
                #[derive(Default, Deserialize)]
                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                struct Chosen {
                    #[serde(default)]
                    value: String,
                }
                let chosen: Chosen = crate::decoded(&values, "the respondent's answer")?;
                let requests = match chosen.value.as_str() {
                    PRESET_VALUES if !state.preset.is_empty() => {
                        state.preset_only = true;
                        state.values_actor = by.into();
                        ask(&mut state, "make", Phase::Making)
                    }
                    UNMADE => unmade_by(&mut state, &actor),
                    EDIT_VALUES => values::read(&mut state),
                    // Not one of the choices: the card is shown again.
                    _ => ask(&mut state, "values-ask", Phase::Asking),
                };
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "pages-revise" {
                let requests = handle_pages_revise(&mut state, &action, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "pin-large" {
                let requests = pins::large_answered(&mut state);
                return Ok((state, requests));
            }
            if entry.what == "rule-check" {
                let requests = rules::answered_by(&mut state, &action, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "pin-check" {
                let requests = pins::answered_by(&mut state, &action, &values, &actor);
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            if entry.what == "differ" {
                let requests = match action.as_str() {
                    APPLY => {
                        // The drawing's values stand: the model gives the
                        // generator's parameters for them, and the part is
                        // made again in place.
                        let mut requests = vec![Request::Record {
                            decisions: vec![lands_decision(&state, APPLY, &actor)],
                        }];
                        // What the item showed: the next round must change it.
                        state.applied += 1;
                        state.differ_applied = core::mem::take(&mut state.differ);
                        // The respondent's go is a new round of tries.
                        state.attempt = 1;
                        state.preset_only = false;
                        let who = if is_agent(&actor) {
                            "The agent"
                        } else {
                            "The person"
                        };
                        state.note = format!(
                            "{who} chose the drawing's values over the lands the generator made: {}. Give the generator's parameters that make the lands as the land pattern states.",
                            state.note
                        );
                        requests.extend(ask(&mut state, "values", Phase::Values));
                        requests
                    }
                    KEEP => {
                        if is_agent(&actor) {
                            state.note = "An agent cannot override mismatched package lands with 'keep'; fix the drawing/generator values or have a person confirm it.".into();
                            ask(&mut state, "differ", Phase::Asking)
                        } else {
                            let mut requests = vec![Request::Record {
                                decisions: vec![lands_decision(&state, KEEP, &actor)],
                            }];
                            state.differ.clear();
                            let told = state.note.clone();
                            requests.extend(made(&mut state, "kept", false, &told));
                            requests
                        }
                    }
                    // Not one of the item's actions: it is shown again.
                    _ => ask(&mut state, "differ", Phase::Asking),
                };
                state.open.sort_by_key(|o| o.id);
                return Ok((state, requests));
            }
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Chosen {
                value: String,
            }
            let choice = codec::read::<Chosen>(values.as_bytes(), limit)
                .map(|chosen| chosen.value)
                .unwrap_or_default();
            let offered = choice == FROM_DRAWING
                || choice == custom_pkg::CUSTOM_CHOICE
                || state.choices.iter().any(|c| c.value() == choice);
            let requests = if choice == MORE_CHOICES {
                // The next page of fitting presets, read from the held reply.
                state.choice_page = state.choice_page.saturating_add(1);
                if state.match_handle.is_empty() {
                    ask(&mut state, "choose", Phase::Choosing)
                } else {
                    ask(&mut state, "match-page", Phase::Choosing)
                }
            } else if offered {
                decided(
                    &mut state,
                    &choice,
                    by,
                    format!("Chosen by {}.", actor_phrase(by)),
                    Confidence::High,
                )
            } else {
                // Not one of the candidates: the decision is asked again.
                ask(&mut state, "choose", Phase::Choosing)
            };
            (state, requests)
        }
        (
            Some(mut state),
            Event::Input {
                id,
                action,
                values,
                actor,
            },
        ) if id != 0 && id == state.values_item => {
            let requests = values::input_by(&mut state, &action, &values, &actor);
            (state, requests)
        }
        (
            Some(mut state),
            Event::Input {
                id,
                action,
                values,
                actor,
            },
        ) if id != 0 && id == state.modes.item => {
            let requests = modes::input_by(&mut state, &action, &values, &actor);
            (state, requests)
        }
        (
            Some(state),
            Event::Changed { .. }
            | Event::Child { .. }
            | Event::Input { .. }
            | Event::Signal { .. },
        ) => (state, Vec::new()),
    };
    state.open.sort_by_key(|o| o.id);
    Ok((state, requests))
}

/// Verify chunk rows against pin-table page text, falling back to package
/// drawing/land-pattern pages ONLY when an exposed-pad row is the sole item
/// missing from `pin_pages`.
fn handle_pin_cite(state: &mut State, text: &str, allow_ep_fallback: bool) -> Vec<Request> {
    pins::handle_cite(state, text, allow_ep_fallback)
}

pub(crate) fn advance_after_pin_cite(state: &mut State) -> Vec<Request> {
    if state.fn_texts.iter().any(|t| !t.is_empty()) {
        state.fn_cited = u32::try_from(
            state
                .fn_texts
                .iter()
                .position(|t| !t.is_empty())
                .unwrap_or(0),
        )
        .unwrap_or(0);
        state.fn_found.clear();
        ask(state, "pin-fcite", Phase::PinCite)
    } else {
        pins::cited(state)
    }
}

/// Handle a mid-run pin-table page-range revision (`pages/revise`): supports
/// either `{"fields":{"pin_table":"18","pin_table_last":"20"}}` or a decision
/// value `"18-20"` / `"18"` / `"give_up"`, validates against the document's
/// page count and [`MAX_PIN_TABLE_PAGES`], and re-reads the widened range
/// without losing settled earlier stages.
fn handle_pages_revise(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Fields {
        #[serde(default)]
        pin_table: String,
        #[serde(default)]
        pin_table_last: String,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Answered {
        #[serde(default)]
        value: String,
        #[serde(default)]
        fields: Fields,
    }
    let parsed: Answered = codec::read(values.as_bytes(), limits::EVENT_BYTES).unwrap_or_default();
    if action == "give_up" || parsed.value.trim().eq_ignore_ascii_case("give_up") {
        return pins::give_up_after_revise(state);
    }
    if (action == "page_image" || parsed.value.trim().eq_ignore_ascii_case("page_image"))
        && state.host_vision
    {
        state.page_revise_invalid = 0;
        state.page_revisions = state.page_revisions.saturating_add(1);
        state.pin_page_image_forced = true;
        state.pin_image_pages = pins::pages_to_render_for_chunk(state);
        state.pin_images.clear();
        state.pin_page_image_read = false;
        state.note = format!(
            "Read every pin number, name, and type directly from the rendered page image(s) of {}; rows not confirmed verbatim in extracted text will be stored as unverified (page_image).",
            state.pages.pin_pages_words()
        );
        let by = respondent(actor);
        let settled = decision(
            "pages/revise",
            KIND_PAGES,
            format!(
                "Which pages of {} hold the pin table of {}?",
                state.pages.document, state.part
            ),
            answer(
                "page_image",
                by,
                format!(
                    "Escalated by {} to rendered page image reading for {} of {} (stored as unverified; requires visual confirmation).",
                    actor_phrase(by),
                    state.pages.pin_pages_words(),
                    state.pages.document
                ),
                vec![verified("page-in-document", true, "")],
                Confidence::Medium,
            ),
            Status::Settled,
        );
        let mut requests = vec![Request::Record {
            decisions: vec![settled],
        }];
        requests.extend(ask(state, "pin-page-image", Phase::PinText));
        return requests;
    }
    let range = if !parsed.fields.pin_table.trim().is_empty() {
        let first = parsed.fields.pin_table.trim().parse::<u32>().ok();
        let last = if parsed.fields.pin_table_last.trim().is_empty() {
            first
        } else {
            parsed.fields.pin_table_last.trim().parse::<u32>().ok()
        };
        first.zip(last)
    } else {
        parse_page_range(parsed.value.trim())
    };
    let Some((first, last)) = range else {
        state.page_revise_invalid = state.page_revise_invalid.saturating_add(1);
        if state.page_revise_invalid >= 2 {
            return pins::give_up_after_revise(state);
        }
        state.note =
            "Give a valid page range such as \"18-20\" (or fields pin_table/pin_table_last), or choose \"give_up\".".into();
        return ask(state, "pages-revise", Phase::Pins);
    };
    let max_page = state
        .sheets
        .iter()
        .find(|s| s.title == state.pages.document)
        .or_else(|| state.sheets.first())
        .map_or(0, |s| s.pages);
    if first == 0 || last < first || (max_page > 0 && last > max_page) {
        state.page_revise_invalid = state.page_revise_invalid.saturating_add(1);
        if state.page_revise_invalid >= 2 {
            return pins::give_up_after_revise(state);
        }
        state.note = format!(
            "Page range {first}-{last} is outside {} (pages 1 to {max_page}).",
            state.pages.document
        );
        return ask(state, "pages-revise", Phase::Pins);
    }
    if last - first + 1 > MAX_PIN_TABLE_PAGES {
        state.page_revise_invalid = state.page_revise_invalid.saturating_add(1);
        if state.page_revise_invalid >= 2 {
            return pins::give_up_after_revise(state);
        }
        state.note = format!(
            "The revised pin table runs from page {first} to {last}, more than {MAX_PIN_TABLE_PAGES} pages."
        );
        return ask(state, "pages-revise", Phase::Pins);
    }
    state.page_revise_invalid = 0;
    state.pages.pin_table = first;
    state.pages.pin_table_last = if last > first { last } else { 0 };
    state.page_revisions = state.page_revisions.saturating_add(1);
    state.attempt = 1;
    state.chunk_attempt = 1;
    state.table_asks = 0;
    state.note.clear();
    state.pin_text.clear();
    state.pin_page_blind = false;
    state.pin_page_diagram = false;
    state.pin_images.clear();
    state.pin_image_pages.clear();
    state.pin_page_image_read = false;
    state.pin_page_image_forced = false;
    state.any_pin_page_image = false;
    state.pin_polarity_evidence.clear();
    state.committed_pins.clear();
    let by = respondent(actor);
    let settled = decision(
        "pages/revise",
        KIND_PAGES,
        format!(
            "Which pages of {} hold the pin table of {}?",
            state.pages.document, state.part
        ),
        answer(
            &state.pages.pin_pages(),
            by,
            format!(
                "Revised by {} to {} of {}.",
                actor_phrase(by),
                state.pages.pin_pages_words(),
                state.pages.document
            ),
            vec![verified("page-in-document", true, "")],
            Confidence::Medium,
        ),
        Status::Settled,
    );
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(ask(state, "pin-read", Phase::PinText));
    requests
}

fn parse_page_range(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((a, b)) = trimmed
        .split_once('-')
        .or_else(|| trimmed.split_once("..="))
        .or_else(|| trimmed.split_once(".."))
    {
        let first = a.trim().parse::<u32>().ok()?;
        let last = b.trim().parse::<u32>().ok()?;
        Some((first, last))
    } else {
        let single = trimmed.parse::<u32>().ok()?;
        Some((single, single))
    }
}

/// The plugin, as the SDK exports it.
pub struct PartDesign;

impl Plugin for PartDesign {
    type State = State;
    const ID: &'static str = "part-design";
    const VERSION: u32 = 1;
    const TITLE: &'static str = "Part design";
    const LICENCE: &'static str = "MIT OR Apache-2.0";

    fn step(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
        step(state, event)
    }
}

export_plugin!(PartDesign);

/// `library.generate_part` with the values: the model's (by their handle),
/// the person's, or none (the preset's own). A dry run only checks them
/// against the generator's rules.
fn make_call(state: &State, id: u32, dry_run: bool) -> Request {
    // The values in the generator's units, as the plugin converted them
    // from what the model read as printed.
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Made<'a> {
        id: u64,
        kind: &'a str,
        revision: u64,
    }
    /// The values read off the drawing; the person's; or none: the
    /// preset's own, which the person chose.
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    #[serde(untagged)]
    enum Params<'a> {
        Read(lengths::Bare<'a>),
        Person(&'a BTreeMap<String, i64>),
        Preset {},
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Make<'a> {
        generator: &'a str,
        name: &'a str,
        params: Params<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        preset: Option<&'a str>,
        /// Made again after a mismatch: the next revision of the
        /// same part, not a second part.
        #[serde(skip_serializing_if = "Option::is_none")]
        replaces: Option<Made<'a>>,
        scope: &'a str,
    }
    let read_with_derived;
    let params = if !state.person_params.is_empty() {
        Params::Person(&state.person_params)
    } else if state.preset_only {
        Params::Preset {}
    } else if state.generator == "gull-wing"
        && matches!(
            state.read_params.get("overall_height_max"),
            Some(lengths::Param::Whole(h)) if *h > 0
        )
        && !state.read_params.contains_key("body_height")
    {
        let mut derived = state.read_params.clone();
        derived.insert("body_height".into(), lengths::Param::Whole(0));
        read_with_derived = derived;
        Params::Read(lengths::Bare(&read_with_derived))
    } else {
        Params::Read(lengths::Bare(&state.read_params))
    };
    Request::Call {
        id,
        entry: "library.generate_part".into(),
        params: json(&Make {
            generator: &state.generator,
            name: part_number(&state.part),
            params,
            preset: (!state.preset.is_empty()).then_some(state.preset.as_str()),
            replaces: (state.root_id > 0).then_some(Made {
                id: state.root_id,
                kind: "component",
                revision: state.root_revision,
            }),
            scope: "component",
        }),
        want: vec![
            "/outcome/report/root".into(),
            "/outcome/report/revisions".into(),
        ],
        dry_run,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_number_is_a_word_of_the_part_s_name() {
        assert!(names("Texas Instruments TPS22990DMLR", "tps22990dmlr"));
        assert!(names("EXR-22", "EXR-22"));
        assert!(!names("Texas Instruments TPS22990DMLR", "TPS22990"));
        assert!(!names("EXR-22", ""));
    }

    #[test]
    fn a_code_is_found_where_it_is_written() {
        assert!(written("PACKAGE OUTLINE  sot-23-6 (DBV)", "SOT-23-6"));
        assert!(written("PACKAGE OUTLINE SOT-\n23-6", "SOT-23-6"));
        assert!(!written("PACKAGE OUTLINE SOT-23-5", "SOT-23-6"));
        assert!(!written("anything", " "));
    }

    #[test]
    fn a_drawing_page_has_no_text_to_search() {
        assert!(!searchable("=== page 2 ===\n\n=== page 3 ===\n\n"));
        assert!(!searchable("=== page 31 ===\nDBV0005A\n"));
        assert!(searchable(
            "=== page 31 ===\nPACKAGE OUTLINE DBV0005A SOT-23 5 LEADS 0.95 MM PITCH\n"
        ));
    }

    #[test]
    fn the_pages_read_are_each_page_once_in_order() {
        let pages = Pages {
            document: "a.pdf".into(),
            pin_table: 3,
            drawing: 31,
            land_pattern: 31,
            ordering: 4,
            ..Pages::default()
        };
        assert_eq!(pages_to_read(&pages), "4, 31");
    }

    /// A run started on `part`, as the host starts it.
    pub(crate) fn started(part: &str) -> Result<State, String> {
        let inputs = json(&Inputs {
            part: part.into(),
            datasheets: vec![Sheet {
                title: "a.pdf".into(),
                pages: 3,
            }],
            artwork: Vec::new(),
            artwork_licence: String::new(),
        });
        let (state, _) = step(
            None,
            Event::Start {
                inputs,
                policies: "{\"format\": 1, \"decisions\": {}}".into(),
                host: sparksmith_generator_sdk::step::wire::Host {
                    window: true,
                    vision: false,
                },
                via: String::new(),
            },
        )?;
        Ok(state)
    }

    /// Every stage reported at its longest, a part name at its longest and
    /// many questions open: the summary stays one sentence within the
    /// wire's bound, each reason within its own, and the stages keep the
    /// flow's order, a report again replacing the first.
    #[test]
    fn a_run_through_every_stage_stays_within_the_summary_bound() -> Result<(), String> {
        let mut state = started(&"Exemplar EXR-6DBVR ".repeat(40))?;
        let long = "a reason that goes on ".repeat(30);
        let names = [
            STAGE_PACKAGE,
            STAGE_PINS,
            Stage::Modes.name(),
            Stage::Devices.name(),
            Stage::Rules.name(),
            Stage::Marking.name(),
            Stage::Publish.name(),
        ];
        for stage in names {
            report(&mut state, stage, STATUS_OPEN, &long);
        }
        report(
            &mut state,
            STAGE_PINS,
            STATUS_DONE,
            "Its 6 pins are applied.",
        );
        for outcome in [Outcome::Made, Outcome::Partial] {
            let line = summary_line(&state, outcome, 300, false);
            assert!(
                line.len() <= limits::NAME_BYTES,
                "{} bytes: {line}",
                line.len()
            );
            assert!(
                line.ends_with(
                    "; 300 questions open (package, defaults, modes, rules, marking, publish)."
                ),
                "{line}"
            );
        }
        assert_eq!(
            state
                .stages
                .iter()
                .map(|s| s.stage.as_str())
                .collect::<Vec<_>>(),
            names
        );
        assert!(state.stages.iter().all(|s| s.reason.len() <= REASON_BYTES));
        assert_eq!(state.stages[1].status, STATUS_DONE);
        // The run ends through the step with that sentence, and the
        // result carries the stages.
        let requests = done(&mut state);
        let Some(Request::Done {
            summary, result, ..
        }) = requests.last()
        else {
            return Err("the run did not end".into());
        };
        assert!(summary.len() <= limits::NAME_BYTES);
        assert!(result.contains("\"stages\":[{\"reason\""), "{result}");
        Ok(())
    }

    /// Only the generator's own typed refusal of the values (`param.*`)
    /// reaches the values card. Any other refusal of the package's making
    /// (the window busy, out of reach) ends the run with its words on the
    /// package's line. No refusal text becomes the summary, which is a
    /// name, however long the refusal and the part's name.
    #[test]
    fn a_refusal_not_the_generator_s_is_never_a_values_card_or_a_name() -> Result<(), String> {
        let long = "the window is busy with something ".repeat(12);
        for code in ["param.out_of_range", "gate.reach", "live.busy"] {
            let mut state = started(&"Exemplar EXR-6DBVR ".repeat(40))?;
            // Attempts spent, with the `ask` policy: a values refusal goes to
            // the person now.
            state.attempt = state.attempts_values;
            state.ask_lands = true;
            let entry = open(&mut state, "make", 0);
            let (state, requests) = step(
                Some(state),
                Event::Reply {
                    id: entry.id,
                    handle: String::new(),
                    view: String::new(),
                    cut: false,
                    revision: None,
                    refusal: Some(sparksmith_generator_sdk::step::wire::Refusal {
                        code: code.into(),
                        message: format!("Refused library.generate_part: {long}"),
                    }),
                },
            )?;
            let values_card = requests.iter().any(
                |r| matches!(r, Request::Decide { decision, .. } if decision.kind == KIND_VALUES),
            );
            let generator_s = code.starts_with("param.");
            assert!(values_card || !generator_s, "{code}: {requests:?}");
            if !generator_s {
                assert!(!values_card, "{code} became a values card");
                let package = state
                    .stages
                    .iter()
                    .find(|s| s.stage == STAGE_PACKAGE)
                    .ok_or("no package line")?;
                assert_eq!(package.status, STATUS_FAILED);
                assert!(package.reason.contains(code), "{}", package.reason);
            }
            for request in &requests {
                if let Request::Done { summary, .. } = request {
                    assert!(
                        summary.len() <= limits::NAME_BYTES,
                        "{} bytes",
                        summary.len()
                    );
                    assert!(!summary.contains("window is busy"), "{summary}");
                    assert!(!summary.contains("Refused"), "{summary}");
                }
            }
            // What the plugin asks for passes the wire's own check.
            sparksmith_generator_sdk::step::wire::Output {
                state: String::new(),
                requests,
            }
            .check()
            .map_err(|p| format!("{code}: {}", p.message))?;
        }
        Ok(())
    }

    #[test]
    fn the_summary_counts_the_questions_left_open() -> Result<(), String> {
        let mut state = started("Exemplar EXR-6DBVR")?;
        report(&mut state, STAGE_PACKAGE, STATUS_DONE, "Made.");
        // With 0 Parts created, Partial must never claim "Made ...".
        assert_eq!(
            summary_line(&state, Outcome::Partial, 0, false),
            "Incomplete for Exemplar EXR-6DBVR: 0 Parts created, not published."
        );
        report(&mut state, STAGE_PINS, STATUS_OPEN, "Stopped on pins.");
        assert_eq!(
            summary_line(&state, Outcome::Partial, 0, false),
            "Incomplete for Exemplar EXR-6DBVR: stopped at pins (0 Parts created)."
        );
        // Once a Part draft actually exists, Partial truthfully reports it
        // alongside any open stage names.
        state.part_draft = 42;
        assert_eq!(
            summary_line(&state, Outcome::Partial, 0, false),
            "Made Exemplar EXR-6DBVR, not published; pins open."
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 1, false),
            "Made and published Exemplar EXR-6DBVR; 1 question open (pins)."
        );
        // A ledger too long to read whole in one view: at least that many.
        assert_eq!(
            summary_line(&state, Outcome::Made, 5, true),
            "Made and published Exemplar EXR-6DBVR; at least 5 questions open (pins)."
        );
        // When no stages remain open, the summary omits any parenthetical stage list.
        report(&mut state, STAGE_PINS, STATUS_DONE, "All pins applied.");
        assert_eq!(
            summary_line(&state, Outcome::Partial, 0, false),
            "Made Exemplar EXR-6DBVR, not published."
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 1, false),
            "Made and published Exemplar EXR-6DBVR; 1 question open."
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 5, true),
            "Made and published Exemplar EXR-6DBVR; at least 5 questions open."
        );
        Ok(())
    }

    #[test]
    fn summary_names_open_stages_when_questions_or_stages_remain_open() -> Result<(), String> {
        let mut state = started("Exemplar EXS-6DBVR")?;
        report(&mut state, STAGE_PACKAGE, STATUS_DONE, "Made.");
        report(&mut state, STAGE_PINS, STATUS_DONE, "Applied.");
        report(&mut state, Stage::Publish.name(), STATUS_DONE, "Published.");

        // Clean completion: no open stages and no open questions.
        assert_eq!(
            summary_line(&state, Outcome::Made, 0, false),
            "Made and published Exemplar EXS-6DBVR."
        );

        // F22: Unresolved optional marking stage named explicitly both with
        // open questions and when marking was recorded as unverified (`open == 0`).
        report(
            &mut state,
            Stage::Marking.name(),
            STATUS_OPEN,
            "It is not marked: no marking table found.",
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 0, false),
            "Made and published Exemplar EXS-6DBVR; marking open."
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 1, false),
            "Made and published Exemplar EXS-6DBVR; 1 question open (marking)."
        );

        // Multiple open stages are listed in stage order.
        report(
            &mut state,
            Stage::Rules.name(),
            STATUS_OPEN,
            "One rule left open.",
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 2, false),
            "Made and published Exemplar EXS-6DBVR; 2 questions open (marking, rules)."
        );
        assert_eq!(
            summary_line(&state, Outcome::Made, 0, false),
            "Made and published Exemplar EXS-6DBVR; marking, rules open."
        );
        Ok(())
    }

    #[test]
    fn preset_backed_forms_allow_compatible_presets_and_preserve_isolation_and_fail_closed()
    -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. castellated-module + named match module-esp32-s3-wroom-1 -> ALLOWED
        let mut state = started("Espressif ESP32-S3-WROOM-1-N16R8")?;
        state.form = "castellated-module".into();
        state.drawing_read = true;
        state.code_none = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id, want, .. }) = reqs.first() else {
            return Err(format!("expected form-check Data request: {reqs:?}"));
        };
        assert_eq!(
            want,
            &vec![
                "/forms/castellated-module".to_string(),
                "/preset_forms/castellated-module".to_string(),
            ]
        );
        let (state, reqs) = step(
            Some(state),
            reply_ok(*id, r#"{"/preset_forms/castellated-module":["module"]}"#),
        )?;
        assert_eq!(state.form_generators, Some(vec!["module".to_string()]));
        let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
            return Err(format!("expected match Call request: {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *match_id,
                r#"{"/presets/0/why":"named by the part number ESP32-S3-WROOM-1","/presets/*/fits":[true],"/presets/*/generator":["module"],"/presets/*/preset":["module-esp32-s3-wroom-1"]}"#,
            ),
        )?;
        assert_eq!(state.generator, "module");
        assert_eq!(state.preset, "module-esp32-s3-wroom-1");
        assert!(
            reqs.iter()
                .any(|r| matches!(r, Request::Call { entry, .. } if entry == "library.generators")),
            "expected describe call after preset match: {reqs:?}"
        );

        // 1b. castellated-module with NO matching preset -> falls through to /forms only and fails closed
        let mut state = started("Espressif UNKNOWN-MODULE")?;
        state.form = "castellated-module".into();
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(*id, r#"{"/preset_forms/castellated-module":["module"]}"#),
        )?;
        let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
            return Err("expected match".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *match_id,
                r#"{"/presets/*/fits":[],"/presets/*/generator":[],"/presets/*/preset":[]}"#,
            ),
        )?;
        let Some(Request::Data {
            id: forms_id,
            want: forms_want,
            ..
        }) = reqs.iter().find(|r| matches!(r, Request::Data { .. }))
        else {
            return Err(format!("expected forms lookup: {reqs:?}"));
        };
        assert_eq!(forms_want, &vec!["/forms/castellated-module".to_string()]);
        let (state, reqs) = step(Some(state), reply_ok(*forms_id, "{}"))?;
        assert!(
            state.custom.active,
            "readable drawing with no preset/family routes to custom package"
        );
        assert_eq!(state.phase, Phase::CustomPackage);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Call { entry, .. } if entry == "assist.document_text"
            )),
            "expected custom-pkg-pages read: {reqs:?}"
        );

        // 2. ball-grid STILL blocks gull-wing
        let mut state = started("Example BGA-64")?;
        state.form = "ball-grid".into();
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(*id, r#"{"/forms/ball-grid":{"generator":"grid"}}"#),
        )?;
        assert_eq!(state.form_generators, Some(vec!["grid".to_string()]));
        let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
            return Err("expected match".into());
        };
        let (state, _) = step(
            Some(state),
            reply_ok(
                *match_id,
                r#"{"/presets/0/why":"named BGA-64","/presets/*/fits":[true],"/presets/*/generator":["gull-wing"],"/presets/*/preset":["gull-wing-soic-8-3.9"]}"#,
            ),
        )?;
        assert!(
            state.preset.is_empty(),
            "gull-wing must never match ball-grid"
        );
        assert!(state.generator.is_empty());

        // 3. square-lga blocks incompatible no-lead preset and routes to ground-up custom package
        let mut state = started("Example LGA-16")?;
        state.form = "square-lga".into();
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        let (state, reqs) = step(Some(state), reply_ok(*id, "{}"))?;
        assert_eq!(state.form_generators, Some(Vec::new()));
        let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
            return Err("expected match".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *match_id,
                r#"{"/presets/0/why":"named LGA-16","/presets/*/fits":[true],"/presets/*/generator":["no-lead"],"/presets/*/preset":["no-lead-qfn-16-3x3-0.5"]}"#,
            ),
        )?;
        assert!(state.preset.is_empty());
        assert!(
            state.custom.active,
            "readable square-lga must enter ground-up custom package"
        );
        assert_eq!(state.phase, Phase::CustomPackage);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Call { entry, .. } if entry == "assist.document_text"
            )),
            "expected custom-pkg-pages read: {reqs:?}"
        );

        // 4. Empty form + weak match wire-to-board STILL blocked (Rank 075 guard) -> routes to custom package
        let mut state = started("Worldsemi WS2812B-2020")?;
        state.form.clear();
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id, want, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        assert_eq!(want, &vec!["/forms".to_string()]);
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *id,
                r#"{"/forms":{"dual-gull-wing":{"generator":"gull-wing"},"ball-grid":{"generator":"grid"}}}"#,
            ),
        )?;
        let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
            return Err("expected match".into());
        };
        let (state, _) = step(
            Some(state),
            reply_ok(
                *match_id,
                r#"{"/presets/0/why":"no preset that fits is named 2020, so it decides nothing","/presets/*/fits":[true],"/presets/*/generator":["wire-to-board"],"/presets/*/preset":["wtb-sh-side-4"]}"#,
            ),
        )?;
        assert!(
            state.preset.is_empty(),
            "weak wire-to-board match must remain blocked when form is absent"
        );
        assert!(state.custom.active);
        assert_eq!(state.phase, Phase::CustomPackage);
        Ok(())
    }

    #[test]
    fn mounting_forwarding_hybrid_confirmation_and_custom_package_lifecycle() -> Result<(), String>
    {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            revision: Some(7),
            refusal: None,
        };

        // 1. Unknown mounting on hybrid form `tactile-switch` with 1 SMT preset
        //    must ask the person to confirm rather than auto-selecting SMT.
        let mut state = started("Omron B3F-1000")?;
        state.code = "B3F-1000".into();
        state.form = "tactile-switch".into();
        state.mounting.clear();
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id: fc_id, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(*fc_id, r#"{"/preset_forms/tactile-switch":["tactile"]}"#),
        )?;
        let Some(Request::Call { id: m_id, .. }) = reqs.first() else {
            return Err("expected match".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *m_id,
                r#"{"/presets/0/why":"4 terminals, 4.5 mm pitch","/presets/*/fits":[true],"/presets/*/generator":["tactile"],"/presets/*/preset":["tactile-b3s-1000"],"/presets/*/mounting":["surface_mount"]}"#,
            ),
        )?;
        assert_eq!(
            state.phase,
            Phase::Choosing,
            "hybrid form with unknown mounting must ask confirmation, never auto-select"
        );
        let Some(Request::Decide {
            decision,
            recommended,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected choose card: {reqs:?}"));
        };
        assert!(
            recommended.is_empty(),
            "hybrid form with omitted mounting must have NO recommendation (even for --accept-recommended), got: {recommended:?}"
        );
        assert!(
            decision.question.contains("mounting style"),
            "choose question must warn about unstated mounting style: {}",
            decision.question
        );
        assert!(
            decision
                .candidates
                .iter()
                .any(|c| c.value == custom_pkg::CUSTOM_CHOICE),
            "choose card must offer direct custom package authoring: {:?}",
            decision.candidates
        );

        // 2. Explicit through_hole mounting forwards `"mounting":"through_hole"`
        //    to library.match_generators and routes to custom package when 0 fit.
        let mut state = started("Omron B3F-1000")?;
        state.code = "B3F-1000".into();
        state.form = "tactile-switch".into();
        state.mounting = "through_hole".into();
        state.terminals = 4;
        state.pitch = "4.5mm".into();
        state.drawing_read = true;
        state.pages = Pages {
            document: "b3f.pdf".into(),
            pin_table: 1,
            drawing: 4,
            ..Pages::default()
        };
        let reqs = start_matching(&mut state);
        let Some(Request::Data { id: fc_id, .. }) = reqs.first() else {
            return Err("expected form-check".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(*fc_id, r#"{"/preset_forms/tactile-switch":["tactile"]}"#),
        )?;
        let Some(Request::Call {
            id: m_id, params, ..
        }) = reqs.first()
        else {
            return Err("expected match".into());
        };
        assert!(
            params.contains(r#""mounting":"through_hole""#),
            "match_generators must forward mounting style: {params}"
        );
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *m_id,
                r#"{"/presets/0/why":"surface-mount preset, not through-hole","/presets/*/fits":[false],"/presets/*/generator":["tactile"],"/presets/*/preset":["tactile-b3s-1000"],"/presets/*/mounting":["surface_mount"]}"#,
            ),
        )?;
        let Some(Request::Data { id: forms_id, .. }) =
            reqs.iter().find(|r| matches!(r, Request::Data { .. }))
        else {
            return Err(format!("expected forms lookup: {reqs:?}"));
        };
        let (state, reqs) = step(Some(state), reply_ok(*forms_id, "{}"))?;
        assert!(state.custom.active);
        assert_eq!(state.phase, Phase::CustomPackage);

        // Drive custom-pkg-pages -> custom-pkg -> inspect -> dry -> apply -> custom-body -> inspect -> dry -> apply -> pin-terminals (draft!)
        let Some(Request::Call { id: pages_id, .. }) = reqs.first() else {
            return Err(format!("expected custom-pkg-pages: {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *pages_id,
                handle: "blob:pages".into(),
                view: String::new(),
                cut: false,
                revision: Some(7),
                refusal: None,
            },
        )?;
        let Some(Request::Model {
            id: pkg_model_id,
            prompt,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-pkg model request: {reqs:?}"));
        };
        assert_eq!(prompt, "custom-package");
        let (state, reqs) = step(
            Some(state),
            Event::Model {
                id: *pkg_model_id,
                answers: vec![String::new()],
                handles: vec!["blob:pkg1".into()],
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        let Some(Request::Data { id: inspect_id, .. }) = reqs.first() else {
            return Err(format!("expected custom-pkg-inspect: {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *inspect_id,
                r#"{"/name":"Omron B3F-1000","/designator_prefix":"SW","/provenance":"b3f.pdf p.4","/mounting":"through_hole","/envelope_mm/0":6,"/terminals/*/designation":["1","2","3","4"],"/pads/0/number":"1"}"#,
            ),
        )?;
        let Some(Request::Call {
            id: dry_id,
            entry,
            params,
            dry_run,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-pkg-dry: {reqs:?}"));
        };
        assert_eq!(entry, "library.create_custom_package");
        assert!(*dry_run);
        assert!(params.contains(r#""$ref":"blob:pkg1""#), "{params}");
        assert!(params.contains(r#""expected_revision":7"#), "{params}");
        let (state, reqs) = step(Some(state), reply_ok(*dry_id, r#"{"/dry_run":true}"#))?;
        let Some(Request::Call {
            id: apply_id,
            entry,
            dry_run,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-pkg-apply: {reqs:?}"));
        };
        assert_eq!(entry, "library.create_custom_package");
        assert!(!*dry_run);
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *apply_id,
                handle: String::new(),
                view: r#"{"/outcome/report/root":{"kind":"component","id":10,"revision":1},"/outcome/report/revisions":[{"kind":"component","id":10,"revision":1},{"kind":"package","id":12,"revision":1},{"kind":"footprint","id":13,"revision":1}]}"#.into(),
                cut: false,
                revision: Some(8),
                refusal: None,
            },
        )?;
        assert_eq!(state.root_id, 10);
        assert_eq!(state.component_draft, 10);
        assert_eq!(state.package_id, 12);
        assert_eq!(state.phase, Phase::CustomBody);
        let Some(Request::Model {
            id: body_model_id,
            prompt,
            context,
            ..
        }) = reqs.iter().find(|r| matches!(r, Request::Model { .. }))
        else {
            return Err(format!("expected custom-body model request: {reqs:?}"));
        };
        assert_eq!(prompt, "custom-body");
        assert!(context.iter().any(|c| c == "blob:pkg1"));
        let (state, reqs) = step(
            Some(state),
            Event::Model {
                id: *body_model_id,
                answers: vec![String::new()],
                handles: vec!["blob:body1".into()],
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        let Some(Request::Data {
            id: binspect_id, ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-body-inspect: {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *binspect_id,
                r#"{"/name":"Omron B3F-1000","/spec/title":"B3F-1000","/spec/operations/0/op":"box"}"#,
            ),
        )?;
        let Some(Request::Call {
            id: bdry_id,
            entry,
            dry_run,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-body-dry: {reqs:?}"));
        };
        assert_eq!(entry, "library.author_part_file");
        assert!(*dry_run);
        let (state, reqs) = step(
            Some(state),
            reply_ok(
                *bdry_id,
                r#"{"/ok":true,"/leads_matched":4,"/leads_total":4,"/unmatched_leads":[],"/bytes_len":1024}"#,
            ),
        )?;
        let Some(Request::Call {
            id: bapply_id,
            entry,
            params,
            dry_run,
            ..
        }) = reqs.first()
        else {
            return Err(format!("expected custom-body-apply: {reqs:?}"));
        };
        assert_eq!(entry, "library.author_part_file");
        assert!(!*dry_run);
        assert!(params.contains(r#""package":12"#), "{params}");
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *bapply_id,
                handle: String::new(),
                view: r#"{"/leads_matched":4,"/leads_total":4,"/unmatched_leads":[],"/bytes_len":1024}"#.into(),
                cut: false,
                revision: Some(9),
                refusal: None,
            },
        )?;
        assert!(state.custom.body_attached);
        assert_eq!(state.phase, Phase::PinText);
        // Verify pin-terminals uses draft package target!
        let Some(Request::Call { entry, params, .. }) =
            reqs.iter().find(|r| matches!(r, Request::Call { .. }))
        else {
            return Err(format!("expected pin-terminals call: {reqs:?}"));
        };
        assert_eq!(entry, "library.compare_pins");
        assert!(
            params.contains(r#""package":{"draft":12}"#),
            "custom package pin-terminals must target draft package 12: {params}"
        );

        // 3. Explicit custom_package: true (e.g. TI LM2596S KTT0005B stepped flange)
        //    routes directly to CustomPackage without preset matching.
        let mut state = started("Texas Instruments LM2596S-5.0/NOPB")?;
        state.code = "KTT0005B".into();
        state.form = "small-outline-transistor".into();
        state.mounting = "surface_mount".into();
        state.custom_requested = true;
        state.drawing_read = true;
        let reqs = start_matching(&mut state);
        assert!(state.custom.active);
        assert_eq!(state.phase, Phase::CustomPackage);
        assert!(
            reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "{reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn drawn_land_params_query_stated_page_and_accept_either_package_page() -> Result<(), String> {
        let mut state = started("Raspberry Pi SC0914(7)")?;
        state.attempts_values = 3;
        state.pages = Pages {
            document: "rp2040.pdf".into(),
            drawing: 584,
            land_pattern: 585,
            ..Pages::default()
        };
        state.family = Some(forms::Family {
            generator: "no-lead".into(),
            ..forms::Family::default()
        });
        state.drawn_check = vec![
            ("body_length".into(), 7_000_000),
            ("land_inner_span".into(), 5_400_000),
            ("land_outer_span".into(), 7_750_000),
            ("pad_clearance".into(), 200_000),
        ];

        let mut entries = Vec::new();
        for at in 0..state.drawn_check.len() {
            let entry = open(&mut state, "drawn", u32::try_from(at).unwrap_or(0));
            let req = request_for(&state, &entry);
            let Request::Call { params, .. } = req else {
                return Err(format!("expected library.value_on_page call: {req:?}"));
            };
            let expected_page = if at == 0 {
                "\"page\":584"
            } else {
                "\"page\":585"
            };
            assert!(
                params.contains(expected_page),
                "param {} expected {expected_page}, got {params}",
                state.drawn_check[at].0
            );
            entries.push(entry);
        }

        // body_length (queried p584) accepted via elsewhere p585
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: entries[0].id,
                handle: String::new(),
                view: r#"{"/found":false,"/page_text":"text","/elsewhere":[585],"/words":"not on 584"}"#
                    .into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        assert!(reqs.is_empty());
        assert!(state.not_printed.is_empty());

        // land_inner_span (queried p585) found directly on p585
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: entries[1].id,
                handle: String::new(),
                view: r#"{"/found":true,"/page_text":"text","/matches/*/words":["5.40"]}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        assert!(reqs.is_empty());
        assert!(state.not_printed.is_empty());

        // land_outer_span (queried p585) accepted via elsewhere p584
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: entries[2].id,
                handle: String::new(),
                view: r#"{"/found":false,"/page_text":"text","/elsewhere":[584],"/words":"not on 585"}"#
                    .into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        assert!(reqs.is_empty());
        assert!(state.not_printed.is_empty());

        // pad_clearance (queried p585) missing on both pages -> retry note names both 584 and 585
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: entries[3].id,
                handle: String::new(),
                view: r#"{"/found":false,"/page_text":"text","/elsewhere":[],"/words":"page 585 does not print it"}"#
                    .into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        assert_eq!(state.not_printed.len(), 1);
        assert!(
            state.note.contains("page 584 or 585"),
            "retry note should mention both pages: {}",
            state.note
        );
        assert!(
            reqs.iter().any(|r| matches!(r, Request::Model { .. })),
            "expected retry Model request: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn conflicting_construction_within_same_generator_is_blocked_and_matching_is_allowed()
    -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        let run_case = |part: &str,
                        code: &str,
                        form: &str,
                        form_view: &str,
                        preset_key: &str,
                        construction: &str|
         -> Result<(State, Vec<Request>), String> {
            let mut state = started(part)?;
            state.code = code.into();
            state.form = form.into();
            state.drawing_read = true;
            let reqs = start_matching(&mut state);
            let Some(Request::Data { id: fc_id, .. }) = reqs.first() else {
                return Err(format!("expected form-check: {reqs:?}"));
            };
            let (state, reqs) = step(Some(state), reply_ok(*fc_id, form_view))?;
            let Some(Request::Call { id: match_id, .. }) = reqs.first() else {
                return Err(format!("expected match: {reqs:?}"));
            };
            let match_view = format!(
                r#"{{"/presets/0/why":"named {code}","/presets/*/fits":[true],"/presets/*/generator":["tabbed"],"/presets/*/preset":["{preset_key}"]}}"#
            );
            let (state, reqs) = step(Some(state), reply_ok(*match_id, &match_view))?;
            let Some(Request::Call {
                id: desc_id, entry, ..
            }) = reqs.iter().find(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.generators"),
            )
            else {
                return Err(format!("expected describe call: {reqs:?}"));
            };
            assert_eq!(entry, "library.generators");
            let desc_view = format!(
                r#"{{"/shipped/0/description/params/*/key":["construction","tab"],"/shipped/0/description/params/*/label":["Construction","Tab"],"/shipped/0/description/params/*/type":[{{"enum":{{"choices":[{{"key":"moulded","label":"Moulded"}},{{"key":"flat","label":"Flat"}},{{"key":"led_plcc","label":"PLCC"}}]}}}},{{"enum":{{"choices":[{{"key":"none","label":"None"}}]}}}}],"/shipped/0/description/params/*/default":["moulded","none"],"/shipped/0/description/presets/*/params":[{{"construction":"{construction}","tab":"none"}}]}}"#
            );
            step(Some(state), reply_ok(*desc_id, &desc_view))
        };

        let flat_view = r#"{"/forms/dual-flat-lead":{"generator":"tabbed","set":{"construction":"flat","tab":"none"}}}"#;
        let plcc_view =
            r#"{"/preset_forms/plcc":{"generator":"tabbed","set":{"construction":"led_plcc"}}}"#;

        // 1. Negative control: 5050 + dual-flat-lead vs tabbed-plcc4-5050-ws2812b (led_plcc) -> BLOCKED
        let (state, reqs) = run_case(
            "Worldsemi WS2812B",
            "5050",
            "dual-flat-lead",
            flat_view,
            "tabbed-plcc4-5050-ws2812b",
            "led_plcc",
        )?;
        assert!(
            state.preset.is_empty(),
            "contradictory preset must be cleared"
        );
        assert_eq!(state.form_diagnostic, "unsupported_package_form");
        assert!(
            !reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "must never advance to values-pages on contradiction: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Done { outcome: Outcome::Partial, summary, result }
                    if summary.contains("contradicting form dual-flat-lead")
                        && result.contains("\"package_diagnostic\":\"unsupported_package_form\"")
            )),
            "expected Done blocking contradiction: {reqs:?}"
        );

        // 2. Negative control: SOT-666 + plcc vs tabbed-sot-666 (flat) -> BLOCKED
        let (state, reqs) = run_case(
            "Nexperia 2N7002PS",
            "SOT-666",
            "plcc",
            plcc_view,
            "tabbed-sot-666",
            "flat",
        )?;
        assert!(
            state.preset.is_empty(),
            "contradictory preset must be cleared"
        );
        assert_eq!(state.form_diagnostic, "unsupported_package_form");
        assert!(
            !reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "must never advance to values-pages on contradiction: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                Request::Done { outcome: Outcome::Partial, summary, result }
                    if summary.contains("contradicting form plcc")
                        && result.contains("\"package_diagnostic\":\"unsupported_package_form\"")
            )),
            "expected Done blocking contradiction: {reqs:?}"
        );

        // 3. Positive control: 5050 + plcc vs tabbed-plcc4-5050-ws2812b (led_plcc) -> ALLOWED
        let (state, reqs) = run_case(
            "Worldsemi WS2812B",
            "5050",
            "plcc",
            plcc_view,
            "tabbed-plcc4-5050-ws2812b",
            "led_plcc",
        )?;
        assert_eq!(state.preset, "tabbed-plcc4-5050-ws2812b");
        assert!(state.form_diagnostic.is_empty());
        assert!(
            reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "matching PLCC preset must advance to values-pages: {reqs:?}"
        );

        // 4. Positive control: SOT-666 + dual-flat-lead vs tabbed-sot-666 (flat) -> ALLOWED
        let (state, reqs) = run_case(
            "Nexperia 2N7002PS",
            "SOT-666",
            "dual-flat-lead",
            flat_view,
            "tabbed-sot-666",
            "flat",
        )?;
        assert_eq!(state.preset, "tabbed-sot-666");
        assert!(state.form_diagnostic.is_empty());
        assert!(
            reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "matching dual-flat-lead preset must advance to values-pages: {reqs:?}"
        );

        Ok(())
    }

    #[test]
    fn clean_description_bounds_whitespace_and_rejects_control_chars() {
        assert_eq!(clean_description("   \n\t "), None);
        assert_eq!(clean_description("bad\x07bell"), None);
        assert_eq!(
            clean_description("  36-V, 16-bit\n  I2C\tcurrent monitor  "),
            Some("36-V, 16-bit I2C current monitor".into())
        );
        let long = "a".repeat(300);
        let cleaned = clean_description(&long);
        assert!(cleaned.as_deref().is_some_and(|s| s.len() <= 240));
    }

    #[test]
    fn d3_agent_choose_records_agent_and_never_person() -> Result<(), String> {
        let mut state = started("JSCJ MMBT3904")?;
        state.mpn = "MMBT3904".into();
        state.open.clear();
        state.asking = Some(Decision {
            id: "part/manufacturer".into(),
            kind: publish::KIND_MAKER.into(),
            question: "Who makes MMBT3904?".into(),
            candidates: vec![Candidate {
                value: "JSCJ".into(),
                title: "JSCJ".into(),
                evidence: Vec::new(),
            }],
            answer: None,
            status: Status::Person,
        });
        state.open.push(Open {
            id: 10,
            what: "pub-maker".into(),
            sheet: 0,
        });

        let (_, reqs) = step(
            Some(state.clone()),
            Event::Answer {
                id: 10,
                action: "choose".into(),
                values: r#"{"value":"JSCJ"}"#.into(),
                actor: "agent".into(),
            },
        )?;
        let recorded = reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded pub-maker decision")?;
        let ans = recorded.answer.as_ref().ok_or("missing answer")?;
        assert_eq!(
            ans.by, "agent",
            "headless agent choice must record by=agent"
        );
        assert!(
            !ans.why.to_ascii_lowercase().contains("person"),
            "agent choice prose must never mention person: {}",
            ans.why
        );

        // Positive control: interactive person still records by="person".
        let (_, person_reqs) = step(
            Some(state),
            Event::Answer {
                id: 10,
                action: "choose".into(),
                values: r#"{"value":"JSCJ"}"#.into(),
                actor: "person".into(),
            },
        )?;
        let person_rec = person_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded person pub-maker decision")?;
        let person_ans = person_rec.answer.as_ref().ok_or("missing person answer")?;
        assert_eq!(person_ans.by, "person");
        Ok(())
    }

    #[test]
    fn d3_agent_cannot_override_refused_marking_lands_or_pin_direction_checks() -> Result<(), String>
    {
        // 1. Refused marking check (`mark-check` + `apply`) by agent must be refused.
        let mut mark_state = started("JSCJ MMBT3904")?;
        mark_state.open.clear();
        mark_state.root_id = 1;
        mark_state.component_draft = 2;
        mark_state.marking.page = 1;
        mark_state.marking.document = "mmbt3904.pdf".into();
        mark_state.marking.missing = vec!["\"1AM\"".into()];
        mark_state.marking.lines = vec![marking::Line {
            parts: vec![marking::Part {
                text: "1AM".into(),
                kind: "text".into(),
                name: String::new(),
            }],
            separator: None,
        }];
        mark_state.open.push(Open {
            id: 46,
            what: "mark-check".into(),
            sheet: 0,
        });

        let (after_agent_mark, mark_reqs) = step(
            Some(mark_state.clone()),
            Event::Answer {
                id: 46,
                action: "apply".into(),
                values: "{}".into(),
                actor: "agent".into(),
            },
        )?;
        assert!(
            !mark_reqs
                .iter()
                .any(|r| matches!(r, Request::Record { .. })),
            "agent override of refused marking must never record a decision: {mark_reqs:?}"
        );
        assert!(
            !mark_reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.set_marking")
            ),
            "agent override of refused marking must never apply marking: {mark_reqs:?}"
        );
        assert!(
            mark_reqs
                .iter()
                .any(|r| matches!(r, Request::Item { layout, .. } if layout == "marking")),
            "agent override must re-open marking check with refusal note: {mark_reqs:?}"
        );
        assert!(
            after_agent_mark
                .marking
                .note
                .to_ascii_lowercase()
                .contains("agent"),
            "refusal note should explain agent cannot override: {}",
            after_agent_mark.marking.note
        );

        // Positive control: interactive person CAN confirm marking apply with by="person".
        let (_, person_mark_reqs) = step(
            Some(mark_state),
            Event::Answer {
                id: 46,
                action: "apply".into(),
                values: "{}".into(),
                actor: "person".into(),
            },
        )?;
        let person_mark_dec = person_mark_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected person mark-check decision")?;
        assert_eq!(
            person_mark_dec.answer.as_ref().map(|a| a.by.as_str()),
            Some("person")
        );

        // 2. Refused package lands (`differ` + `keep`) by agent must be refused.
        let mut lands_state = started("TI LM317DCYR")?;
        lands_state.open.clear();
        lands_state.note = "pad length differs by 0.4 mm".into();
        lands_state.differ = r#"{"rows":[]}"#.into();
        lands_state.open.push(Open {
            id: 21,
            what: "differ".into(),
            sheet: 0,
        });
        let (after_agent_lands, lands_reqs) = step(
            Some(lands_state.clone()),
            Event::Answer {
                id: 21,
                action: "keep".into(),
                values: "{}".into(),
                actor: "agent".into(),
            },
        )?;
        assert!(
            !lands_reqs
                .iter()
                .any(|r| matches!(r, Request::Record { .. })),
            "agent keep override on mismatched lands must never record a decision: {lands_reqs:?}"
        );
        assert!(
            lands_reqs
                .iter()
                .any(|r| matches!(r, Request::Item { layout, .. } if layout == "lands")),
            "agent keep override must re-open lands item: {lands_reqs:?}"
        );
        assert!(
            after_agent_lands
                .note
                .to_ascii_lowercase()
                .contains("agent"),
            "refusal note should explain agent cannot override lands: {}",
            after_agent_lands.note
        );

        // Positive control: person CAN keep generated lands with by="person".
        let (_, person_lands_reqs) = step(
            Some(lands_state),
            Event::Answer {
                id: 21,
                action: "keep".into(),
                values: "{}".into(),
                actor: "person".into(),
            },
        )?;
        let person_lands_dec = person_lands_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected person lands decision")?;
        assert_eq!(
            person_lands_dec.answer.as_ref().map(|a| a.by.as_str()),
            Some("person")
        );
        Ok(())
    }

    #[test]
    fn b4_pin_table_up_to_32_pages_accepted_and_over_32_refused() -> Result<(), String> {
        // 13-page STM32F405RGT6 pin table (pp. 49-61) must be accepted.
        let mut state = started("STMicroelectronics STM32F405RGT6")?;
        state.sheets = vec![Sheet {
            title: "stm32f405.pdf".into(),
            pages: 203,
        }];
        state.open.clear();
        state.open.push(Open {
            id: 2,
            what: "pages".into(),
            sheet: 0,
        });
        let (after_ok, reqs_ok) = step(
            Some(state.clone()),
            Event::Model {
                id: 2,
                answers: vec![
                    r#"{"document":"stm32f405.pdf","pin_table":49,"pin_table_last":61,"drawing":185,"ordering":199}"#
                        .into(),
                ],
                handles: vec!["blob:pages".into()],
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        assert_eq!(after_ok.pages.pin_table, 49);
        assert_eq!(after_ok.pages.pin_table_last, 61);
        assert!(
            reqs_ok
                .iter()
                .any(|r| matches!(r, Request::Record { decisions } if decisions.iter().any(|d| d.id == "pages"))),
            "13-page pin table should settle pages decision: {reqs_ok:?}"
        );

        // Negative control: absurdly huge 33-page range (pp. 1-33) is still refused.
        let (after_bad, reqs_bad) = step(
            Some(state),
            Event::Model {
                id: 2,
                answers: vec![
                    r#"{"document":"stm32f405.pdf","pin_table":1,"pin_table_last":33,"drawing":185,"ordering":199}"#
                        .into(),
                ],
                handles: vec!["blob:pages2".into()],
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        assert_eq!(after_bad.pages.pin_table, 0);
        assert!(
            after_bad.note.contains("more than 32 pages"),
            "33-page range must be refused with 32-page cap: {} ({reqs_bad:?})",
            after_bad.note
        );
        Ok(())
    }

    #[test]
    fn b7_revise_pin_pages_mid_run_widens_range_and_resets_attempts() -> Result<(), String> {
        let mut state = started("ST LSM6DS3TR-C")?;
        state.sheets = vec![Sheet {
            title: "lsm6ds3.pdf".into(),
            pages: 100,
        }];
        state.pages = Pages {
            document: "lsm6ds3.pdf".into(),
            pin_table: 20,
            pin_table_last: 20,
            drawing: 90,
            ordering: 95,
            ..Default::default()
        };
        state.terminals = 14;
        state.attempts_pins = 3;
        state.attempt = 3;
        state.chunk_attempt = 3;
        state.table_asks = 3;
        state.note = "Not printed on page 20 as given: pin 8's name VDD".into();
        state.open.clear();

        // Exhausting pin attempts when pages could be widened should offer a page-revision
        // decision rather than immediately ending with unread/partial!
        let note = state.note.clone();
        let reqs = pins::refused(&mut state, note);
        let revise_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Item { id, layout, .. } if layout == "pages-revise" => Some(*id),
                Request::Decide { id, decision, .. } if decision.id == "pages/revise" => Some(*id),
                _ => None,
            })
            .ok_or_else(|| {
                format!("expected page-revision prompt instead of giving up: {reqs:?}")
            })?;

        let (revised, next_reqs) = step(
            Some(state),
            Event::Answer {
                id: revise_id,
                action: "revise_pages".into(),
                values: r#"{"fields":{"pin_table":"18","pin_table_last":"20"}}"#.into(),
                actor: "agent".into(),
            },
        )?;
        assert_eq!(revised.pages.pin_table, 18);
        assert_eq!(revised.pages.pin_table_last, 20);
        assert_eq!(
            revised.attempt, 1,
            "revising pages must reset attempt counter"
        );
        assert!(
            next_reqs
                .iter()
                .any(|r| matches!(r, Request::Call { entry, params, .. } if entry == "assist.document_text" && params.contains("18-20"))),
            "revising pages must re-read widened range 18-20: {next_reqs:?}"
        );

        // Negative control: invalid/oversized range (> 32 pages or out of document bounds) must be refused!
        let mut bad_state = revised.clone();
        bad_state.open.clear();
        bad_state.open.push(Open {
            id: 99,
            what: "pages-revise".into(),
            sheet: 0,
        });
        let (after_bad, bad_reqs) = step(
            Some(bad_state),
            Event::Answer {
                id: 99,
                action: "choose".into(),
                values: r#"{"value":"1-40"}"#.into(),
                actor: "agent".into(),
            },
        )?;
        assert_eq!(
            after_bad.pages.pin_table, 18,
            "oversized range must not overwrite pages"
        );
        assert!(
            bad_reqs.iter().any(
                |r| matches!(r, Request::Decide { decision, .. } if decision.id == "pages/revise")
            ),
            "oversized range must re-open pages/revise: {bad_reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn c1_gull_wing_exposed_pad_forwards_htssop_powerpad_and_keeps_non_ep_clean()
    -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. Positive: 0860 DRV8874PWPR (16-pin HTSSOP PowerPAD, 2.46 x 3.55 mm exposed pad)
        let mut st = started("Texas Instruments DRV8874PWPR")?;
        st.pages = Pages {
            document: "drv8874.pdf".into(),
            pin_table: 3,
            drawing: 39,
            land_pattern: 40,
            ordering: 34,
            ..Default::default()
        };
        st.code = "HTSSOP (PWP)".into();
        st.form = "dual-gull-wing".into();
        st.terminals = 17;
        st.generator = "gull-wing".into();
        st.lengths = vec![
            "pitch".into(),
            "body_length".into(),
            "body_width".into(),
            "span".into(),
            "lead_width".into(),
            "foot_length".into(),
            "land_width".into(),
            "land_length".into(),
            "land_offset".into(),
            "land_row_span".into(),
            "ep_width".into(),
            "ep_length".into(),
        ];
        let mut rules = BTreeMap::new();
        for (k, op) in [
            ("land_width", "stated.pad_width"),
            ("land_length", "stated.pad_length"),
        ] {
            let mut sum = BTreeMap::new();
            sum.insert(op.to_string(), 1);
            rules.insert(k.to_string(), forms::Rule { sum, divide: 1 });
        }
        let mut off_sum = BTreeMap::new();
        off_sum.insert("stated.row_span".to_string(), 1);
        off_sum.insert("span".to_string(), -1);
        off_sum.insert("foot_length".to_string(), 1);
        rules.insert(
            "land_offset".to_string(),
            forms::Rule {
                sum: off_sum,
                divide: 2,
            },
        );
        st.family = Some(forms::Family {
            generator: "gull-wing".into(),
            compatible: Vec::new(),
            set: BTreeMap::from([("sides".to_string(), "two".to_string())]),
            required: vec![
                "leads".into(),
                "pitch".into(),
                "body_length".into(),
                "body_width".into(),
                "span".into(),
                "lead_width".into(),
                "foot_length".into(),
            ],
            lands: forms::Lands {
                set: BTreeMap::new(),
                rules,
            },
        });
        st.values = "blob:vals".into();
        st.open.clear();
        let params_entry = open(&mut st, "params", 0);
        // Model omits ep_width/ep_length in `params` (or supplies ep_terminal) while stating
        // exposed_pad 2.46 x 3.55 mm in `stated`, and also supplies explicit `land_row_span`.
        let params_view = r#"{"/params":{
            "leads": 8,
            "pitch": "0.65 mm",
            "body_length": "5.0 mm",
            "body_width": "4.4 mm",
            "span": "6.4 mm",
            "lead_width": "0.24 mm",
            "foot_length": "0.625 mm",
            "land_row_span": "5.8 mm",
            "ep_terminal": "PAD"
        }}"#;
        let (st, reqs) = step(Some(st), reply_ok(params_entry.id, params_view))?;
        let stated_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected stated Data request: {reqs:?}"))?;
        let stated_view = r#"{"/stated":{
            "count": 16,
            "pitch": {"value": "0.65"},
            "row_span": {"value": "5.8"},
            "pad": {"width": "0.45", "length": "1.5"},
            "exposed_pad": {"width": "2.46", "length": "3.55"}
        }}"#;
        let (mut st, reqs) = step(Some(st), reply_ok(stated_id, stated_view))?;
        assert_eq!(
            st.read_params.get("ep_width"),
            Some(&lengths::Param::Whole(2_460_000)),
            "gull-wing must populate ep_width from stated exposed_pad: {:?}",
            st.read_params
        );
        assert_eq!(
            st.read_params.get("ep_length"),
            Some(&lengths::Param::Whole(3_550_000)),
            "gull-wing must populate ep_length from stated exposed_pad: {:?}",
            st.read_params
        );
        assert_eq!(
            st.read_params.get("ep_terminal"),
            Some(&lengths::Param::Text("PAD".into())),
            "gull-wing must preserve ep_terminal: {:?}",
            st.read_params
        );
        assert!(
            !st.read_params.contains_key("land_offset"),
            "explicit land_row_span must not collide with injected land_offset: {:?}",
            st.read_params
        );
        // Satisfy all parallel value_on_page checks and verify make_call serializes ep_width/ep_length.
        let check_ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        assert!(
            !check_ids.is_empty(),
            "expected value_on_page checks: {reqs:?}"
        );
        let mut last_reqs = Vec::new();
        for call_id in check_ids {
            let (next_st, next_reqs) = step(
                Some(st),
                reply_ok(
                    call_id,
                    r#"{"/found":true,"/page_text":"text","/matches/*/words":["2.46"]}"#,
                ),
            )?;
            st = next_st;
            last_reqs = next_reqs;
        }
        let make_params = last_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call { entry, params, .. } if entry == "library.generate_part" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .ok_or_else(|| format!("expected library.generate_part call: {last_reqs:?}"))?;
        assert!(
            make_params.contains("\"ep_width\":2460000"),
            "{make_params}"
        );
        assert!(
            make_params.contains("\"ep_length\":3550000"),
            "{make_params}"
        );
        assert!(
            make_params.contains("\"ep_terminal\":\"PAD\""),
            "{make_params}"
        );

        // 2. Negative control: non-EP gull-wing package keeps ep_width/ep_length omitted.
        let mut st_no_ep = started("Texas Instruments SN74HC595DR")?;
        st_no_ep.generator = "gull-wing".into();
        st_no_ep.preset = "gull-wing-soic-16-3.9".into();
        st_no_ep.lengths = vec!["body_length".into(), "ep_width".into(), "ep_length".into()];
        st_no_ep.values = "blob:soic".into();
        st_no_ep.open.clear();
        let p_entry = open(&mut st_no_ep, "params", 0);
        let (st_no_ep, reqs) = step(
            Some(st_no_ep),
            reply_ok(p_entry.id, r#"{"/params":{"body_length":"9.9 mm"}}"#),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request for SOIC")?;
        let (st_no_ep, _) = step(
            Some(st_no_ep),
            reply_ok(s_id, r#"{"/stated":{"count":16,"pitch":{"value":"1.27"}}}"#),
        )?;
        assert!(!st_no_ep.read_params.contains_key("ep_width"));
        assert!(!st_no_ep.read_params.contains_key("ep_length"));
        assert!(!st_no_ep.read_params.contains_key("ep_terminal"));
        Ok(())
    }

    #[test]
    fn e1_module_keepout_forwards_dimensions_and_verifies_on_page() -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. Positive: ESP32-S3-WROOM-1-N8 module with datasheet-cited keepout dimensions.
        let mut st = started("Espressif ESP32-S3-WROOM-1-N8")?;
        st.pages = Pages {
            document: "esp32-s3-wroom-1.pdf".into(),
            pin_table: 11,
            drawing: 42,
            land_pattern: 45,
            ordering: 3,
            ..Default::default()
        };
        st.generator = "module".into();
        st.preset = "module-esp32-s3-wroom-1".into();
        st.attempts_values = 3;
        st.lengths = vec![
            "width".into(),
            "length".into(),
            "keepout_left".into(),
            "keepout_right".into(),
            "keepout_top".into(),
        ];
        st.values = "blob:esp-vals".into();
        st.open.clear();

        // Module values prompt must explicitly ask for antenna/copper keep-out zone.
        let val_entry = open(&mut st, "values", 0);
        let val_req = request_for(&st, &val_entry);
        let Request::Model { values: mv, .. } = val_req else {
            return Err("expected values Model request".into());
        };
        let mv_map: BTreeMap<String, String> = crate::decoded(&mv, "values prompt map")?;
        assert!(
            mv_map
                .get("params")
                .is_some_and(|p| p.to_lowercase().contains("keepout")
                    || p.to_lowercase().contains("keep-out")),
            "module values prompt must explicitly ask for antenna/copper keep-out zone: {mv_map:?}"
        );
        st.open.clear();

        let p_entry = open(&mut st, "params", 0);
        let (st, reqs) = step(
            Some(st),
            reply_ok(
                p_entry.id,
                r#"{"/params":{"keepout_left":"15 mm","keepout_right":"15 mm","keepout_top":"15 mm"}}"#,
            ),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected stated request: {reqs:?}"))?;
        let (mut st, reqs) = step(
            Some(st),
            reply_ok(s_id, r#"{"/stated":{"count":40,"pitch":{"value":"1.27"}}}"#),
        )?;
        assert_eq!(
            st.read_params.get("keepout"),
            Some(&lengths::Param::Flag(true))
        );
        assert_eq!(
            st.read_params.get("keepout_left"),
            Some(&lengths::Param::Whole(15_000_000))
        );
        assert_eq!(
            st.read_params.get("keepout_right"),
            Some(&lengths::Param::Whole(15_000_000))
        );
        assert_eq!(
            st.read_params.get("keepout_top"),
            Some(&lengths::Param::Whole(15_000_000))
        );
        // Must verify keepout dimensions against datasheet via library.value_on_page!
        let keepout_checks: Vec<_> = reqs
            .iter()
            .filter(|r| matches!(r, Request::Call { entry, params, .. } if entry == "library.value_on_page" && params.contains("\"15\"")))
            .collect();
        assert_eq!(
            keepout_checks.len(),
            3,
            "all three positive keepout dimensions must be checked via value_on_page: {reqs:?}"
        );

        // Satisfy all parallel value_on_page calls -> library.generate_part receives keepout params!
        let check_ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        assert!(
            !check_ids.is_empty(),
            "expected value_on_page checks: {reqs:?}"
        );
        let mut pending_reqs = Vec::new();
        for call_id in check_ids {
            let (next_st, next_reqs) = step(
                Some(st),
                reply_ok(
                    call_id,
                    r#"{"/found":true,"/page_text":"text","/matches/*/words":["15 mm"]}"#,
                ),
            )?;
            st = next_st;
            pending_reqs = next_reqs;
        }
        let make_params = pending_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call { entry, params, .. } if entry == "library.generate_part" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .ok_or_else(|| format!("expected library.generate_part call: {pending_reqs:?}"))?;
        assert!(make_params.contains("\"keepout\":true"), "{make_params}");
        assert!(
            make_params.contains("\"keepout_left\":15000000"),
            "{make_params}"
        );
        assert!(
            make_params.contains("\"keepout_right\":15000000"),
            "{make_params}"
        );
        assert!(
            make_params.contains("\"keepout_top\":15000000"),
            "{make_params}"
        );

        // 2. Negative control: unprinted keep-out dimension on text page MUST be refused!
        let mut st_bad = started("Espressif ESP32-S3-WROOM-1-N8")?;
        st_bad.pages = Pages {
            document: "esp32-s3-wroom-1.pdf".into(),
            pin_table: 11,
            drawing: 42,
            land_pattern: 45,
            ordering: 3,
            ..Default::default()
        };
        st_bad.generator = "module".into();
        st_bad.preset = "module-esp32-s3-wroom-1".into();
        st_bad.attempts_values = 3;
        st_bad.attempt = 1;
        st_bad.lengths = vec![
            "keepout_left".into(),
            "keepout_right".into(),
            "keepout_top".into(),
        ];
        st_bad.values = "blob:esp-bad".into();
        st_bad.open.clear();
        let p_bad = open(&mut st_bad, "params", 0);
        let (st_bad, reqs) = step(
            Some(st_bad),
            reply_ok(p_bad.id, r#"{"/params":{"keepout_top":"27 mm"}}"#),
        )?;
        let s_bad = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request for bad keepout")?;
        let (st_bad, reqs) = step(Some(st_bad), reply_ok(s_bad, r#"{"/stated":{}}"#))?;
        let check_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected value_on_page for keepout_top: {reqs:?}"))?;
        let (st_bad, reqs) = step(
            Some(st_bad),
            reply_ok(
                check_id,
                r#"{"/found":false,"/page_text":"text","/words":"27 mm not found on page 45"}"#,
            ),
        )?;
        assert_eq!(st_bad.on_page, "missing");
        assert!(
            reqs.iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package-values")),
            "unprinted keepout dimension must refuse and re-ask package-values: {reqs:?}"
        );

        // 3. Negative control: negative keepout dimension MUST be refused before generation!
        let mut st_neg = started("Espressif ESP32-S3-WROOM-1-N8")?;
        st_neg.generator = "module".into();
        st_neg.preset = "module-esp32-s3-wroom-1".into();
        st_neg.attempts_values = 3;
        st_neg.lengths = vec![
            "keepout_left".into(),
            "keepout_right".into(),
            "keepout_top".into(),
        ];
        st_neg.values = "blob:esp-neg".into();
        st_neg.open.clear();
        let p_neg = open(&mut st_neg, "params", 0);
        let (st_neg, neg_reqs) = step(
            Some(st_neg),
            reply_ok(p_neg.id, r#"{"/params":{"keepout_left":"-5 mm"}}"#),
        )?;
        assert_eq!(
            st_neg.phase,
            Phase::Values,
            "negative keepout must be refused back to Values"
        );
        assert!(
            neg_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package-values")),
            "negative keepout must re-ask package-values: {neg_reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn f12_part_number_preserves_space_containing_digit_bearing_codes() {
        assert_eq!(
            part_number("Taiwan Semiconductor BZV55B5V1 L0G"),
            "BZV55B5V1 L0G"
        );
        assert_eq!(part_number("Omron G5V-1 DC5"), "G5V-1 DC5");
        assert_eq!(
            part_number("Texas Instruments TPS22990DMLR"),
            "TPS22990DMLR"
        );
        assert_eq!(part_number("Vendor NoDigits"), "NoDigits");
        assert_eq!(part_number(""), "");
    }

    #[test]
    fn f14_pages_validates_separate_ordering_document_and_issues_read_ordering()
    -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            refusal: None,
            revision: None,
        };
        let mut st = started("Acme AC9001TR")?;
        st.attempts_pages = 3;
        st.attempt = 1;
        st.sheets = vec![
            Sheet {
                title: "main.pdf".into(),
                pages: 10,
            },
            Sheet {
                title: "ordering.pdf".into(),
                pages: 3,
            },
        ];
        st.open.clear();
        let entry = open(&mut st, "pages", 0);
        // Out-of-range ordering page in `ordering.pdf` (page 5 > 3) must be refused!
        let bad_ans = r#"{"document":"main.pdf","pin_table":2,"drawing":8,"ordering":5,"ordering_document":"ordering.pdf"}"#;
        let (st_bad, bad_reqs) = step(
            Some(st.clone()),
            Event::Model {
                id: entry.id,
                answers: vec![bad_ans.into()],
                handles: Vec::new(),
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        assert_eq!(st_bad.phase, Phase::Pages);
        assert!(
            bad_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "find-pages"))
        );

        // Valid separate `ordering_document` succeeds, omits `ordering` from `pages_to_read`,
        // and issues `read-ordering` after `read`!
        let ok_ans = r#"{"document":"main.pdf","pin_table":2,"drawing":8,"ordering":2,"ordering_document":"ordering.pdf"}"#;
        let (st_ok, ok_reqs) = step(
            Some(st),
            Event::Model {
                id: entry.id,
                answers: vec![ok_ans.into()],
                handles: Vec::new(),
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        assert!(st_ok.pages.has_separate_ordering_doc());
        assert_eq!(st_ok.pages.ordering_doc(), "ordering.pdf");
        assert_eq!(pages_to_read(&st_ok.pages), "8");
        let read_id = ok_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text" && params.contains("main.pdf") => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected read call on main.pdf: {ok_reqs:?}"))?;
        let (st_ro, ro_reqs) = step(
            Some(st_ok),
            reply_ok(
                read_id,
                r#"{"/text":"=== page 8 ===\nSOT-23 mechanical drawing"}"#,
            ),
        )?;
        let ro_id = ro_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text"
                    && params.contains("ordering.pdf")
                    && params.contains("\"pages\":\"2\"") =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| {
                format!("expected read-ordering call on ordering.pdf p.2: {ro_reqs:?}")
            })?;
        let (st_pkg, pkg_reqs) = step(
            Some(st_ro),
            reply_ok(
                ro_id,
                r#"{"/text":"=== page 2 ===\nOrdering Information\nOrder code Package\nAC9001TR SOT-23\n"}"#,
            ),
        )?;
        assert_eq!(st_pkg.phase, Phase::Package);
        assert!(
            pkg_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package"))
        );

        // Normalizing `ordering_document == document` clears `ordering_document`.
        let mut st_same = started("Acme AC9001TR")?;
        st_same.sheets = vec![Sheet {
            title: "main.pdf".into(),
            pages: 10,
        }];
        st_same.open.clear();
        let same_entry = open(&mut st_same, "pages", 0);
        let same_ans = r#"{"document":"main.pdf","pin_table":2,"drawing":8,"ordering":9,"ordering_document":"main.pdf"}"#;
        let (st_same_ok, _) = step(
            Some(st_same),
            Event::Model {
                id: same_entry.id,
                answers: vec![same_ans.into()],
                handles: Vec::new(),
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
        )?;
        assert!(!st_same_ok.pages.has_separate_ordering_doc());
        assert!(st_same_ok.pages.ordering_document.is_empty());
        assert_eq!(pages_to_read(&st_same_ok.pages), "8, 9");
        Ok(())
    }

    #[test]
    fn f15_picture_only_sparse_drawing_accepts_unverified_with_host_vision() -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            refusal: None,
            revision: None,
        };
        let sparse_drawing = "=== page 5 ===\nPackage outline\nDimensions in mm (see figure)\nAll tolerances +/-0.05 mm\n";
        assert!(non_marker_chars(sparse_drawing) >= 40);
        assert!(non_marker_chars(sparse_drawing) < SPARSE_PAGE_CHARS);

        // 1. With `host_vision = true`: picture-only code `SOT883` settles as Status::Unverified
        //    with `written-on-page: false` instead of hard-failing!
        let mut st_vis = started("Nexperia BAT54K")?;
        st_vis.host_vision = true;
        st_vis.pages = Pages {
            document: "bat54.pdf".into(),
            pin_table: 2,
            drawing: 5,
            ..Pages::default()
        };
        st_vis.code = "SOT883".into();
        st_vis.terminals = 2;
        st_vis.attempts_code = 3;
        st_vis.attempt = 1;
        st_vis.open.clear();
        let v_entry = open(&mut st_vis, "verify", 0);
        let view = json(&BTreeMap::from([("/text", sparse_drawing)]));
        let (st_after, reqs) = step(Some(st_vis), reply_ok(v_entry.id, &view))?;
        assert_eq!(st_after.phase, Phase::Matching);
        let recorded = reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or_else(|| format!("expected recorded package/code decision: {reqs:?}"))?;
        assert_eq!(recorded.id, "package/code");
        assert_eq!(recorded.status, Status::Unverified);
        assert!(recorded.answer.as_ref().is_some_and(|a| {
            a.verified
                .iter()
                .any(|c| c.by == "written-on-page" && !c.ok)
        }));

        // 2. Negative control: with `host_vision = false`, unprinted code still hard-fails!
        let mut st_novis = started("Nexperia BAT54K")?;
        st_novis.host_vision = false;
        st_novis.pages = Pages {
            document: "bat54.pdf".into(),
            pin_table: 2,
            drawing: 5,
            ..Pages::default()
        };
        st_novis.code = "SOT883".into();
        st_novis.attempts_code = 3;
        st_novis.attempt = 1;
        st_novis.open.clear();
        let nv_entry = open(&mut st_novis, "verify", 0);
        let (st_nv_after, nv_reqs) = step(Some(st_novis), reply_ok(nv_entry.id, &view))?;
        assert_eq!(st_nv_after.phase, Phase::Package);
        assert!(
            nv_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package"))
        );
        Ok(())
    }

    #[test]
    fn lqfp48_forwards_form_constraints_as_match_params_and_clears_unnamed_multi_recommended()
    -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            refusal: None,
            revision: None,
        };
        let mut st = started("STMicroelectronics STM32F072CBT6")?;
        st.code = "LQFP48".into();
        st.terminals = 48;
        st.pitch = "0.5mm".into();
        st.form = "qfp".into();
        st.mounting = "surface_mount".into();
        st.form_constraints.insert("sides".into(), "four".into());
        st.form_generators = Some(vec!["gull-wing".into()]);
        st.open.clear();
        let m_reqs = ask(&mut st, "match", Phase::Matching);
        let Some(Request::Call {
            id: m_id,
            entry,
            params,
            ..
        }) = m_reqs.first()
        else {
            return Err(format!(
                "expected library.match_generators call: {m_reqs:?}"
            ));
        };
        assert_eq!(entry, "library.match_generators");
        assert!(
            params.contains("\"params\":{\"sides\":\"four\"}"),
            "match call must forward form_constraints as params: {params}"
        );

        // Unnamed multi-choice match leaves `recommended` empty instead of picking choices[0].
        let multi_unnamed = r#"{
            "/presets/0/why": "terminal count and pitch match",
            "/presets/*/fits": [true, true],
            "/presets/*/generator": ["gull-wing", "gull-wing"],
            "/presets/*/preset": ["LQFP-48-7x7", "LQFP-48-10x10"],
            "/near/*/generator": [],
            "/near/*/preset": [],
            "/near/*/misses": []
        }"#;
        let (st_choose, choose_reqs) = step(Some(st), reply_ok(*m_id, multi_unnamed))?;
        assert!(!st_choose.choices_named);
        let Some(Request::Decide {
            recommended,
            decision,
            ..
        }) = choose_reqs.first()
        else {
            return Err(format!("expected choose Decide: {choose_reqs:?}"));
        };
        assert!(
            recommended.is_empty(),
            "unnamed multi-choice match must leave recommended empty: {recommended:?} ({decision:?})"
        );
        Ok(())
    }

    #[test]
    fn rc2_pages_revise_ep_image_fallback_1955_code_flag_and_flag_caps() -> Result<(), String> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.into(),
            cut: false,
            refusal: None,
            revision: None,
        };

        // 1. `pages/revise`: clicking `"revise_pages"` without a page range re-asks on first click
        //    (does NOT immediately give up), keeps candidate title with format hint, and gives up on 2nd invalid click.
        let mut st_rev = started("ST LSM6DS3")?;
        st_rev.sheets = vec![Sheet {
            title: "lsm.pdf".into(),
            pages: 50,
        }];
        st_rev.pages.document = "lsm.pdf".into();
        st_rev.pages.pin_table = 10;
        st_rev.note = "A very long verification failure message ".repeat(6);
        st_rev.open.clear();
        let rev_reqs = ask(&mut st_rev, "pages-revise", Phase::Pins);
        let [
            Request::Decide {
                id: rev_id,
                decision: rev_dec,
                ..
            },
        ] = rev_reqs.as_slice()
        else {
            return Err(format!("expected pages-revise Decide: {rev_reqs:?}"));
        };
        assert!(
            rev_dec
                .candidates
                .iter()
                .any(|c| c.value == "revise_pages" && c.title.contains("18-20")),
            "revise_pages candidate title must carry format hint: {:?}",
            rev_dec.candidates
        );
        let (st_rev1, reqs_rev1) = step(
            Some(st_rev),
            Event::Answer {
                id: *rev_id,
                action: "choose".into(),
                values: r#"{"value":"revise_pages"}"#.into(),
                actor: "person".into(),
            },
        )?;
        let [
            Request::Decide {
                id: rev_id2,
                decision: rev_dec2,
                ..
            },
        ] = reqs_rev1.as_slice()
        else {
            return Err(format!(
                "first revise_pages click must re-ask, not give up: {reqs_rev1:?}"
            ));
        };
        assert_eq!(rev_dec2.id, "pages/revise");
        assert_eq!(st_rev1.page_revise_invalid, 1);
        let (st_rev2, _) = step(
            Some(st_rev1),
            Event::Answer {
                id: *rev_id2,
                action: "choose".into(),
                values: r#"{"value":"revise_pages"}"#.into(),
                actor: "person".into(),
            },
        )?;
        assert!(
            !st_rev2.gave_up.is_empty(),
            "2nd invalid revise click must gracefully give up"
        );

        // 2. F9 EP `pin-ep-cite` -> `pin-page-image` (`2189`): package drawing without text triggers
        //    `pin-page-image` for drawing page(s), and return in `handle_cite` keeps normal rows
        //    Settled while marking EP Unverified / page_image!
        let mut st_ep = started("TI DRV8874")?;
        st_ep.host_vision = true;
        st_ep.terminals = 5;
        st_ep.pages = Pages {
            document: "drv.pdf".into(),
            pin_table: 3,
            drawing: 22,
            land_pattern: 23,
            ..Pages::default()
        };
        let mk_seen = |num: &str, name: &str, code: &str, page: u32| {
            let mut s = pins::Seen::default();
            s.number = num.into();
            s.name = name.into();
            s.code = code.into();
            s.directions = vec!["power_input".into()];
            s.page = Some(page);
            s
        };
        st_ep.chunk_rows = vec![
            mk_seen("1", "VIN", "P", 3),
            mk_seen("2", "GND", "P", 3),
            mk_seen("EP", "EP", "", 22),
        ];
        st_ep.open.clear();
        let ep_entry = open(&mut st_ep, "pin-ep-cite", 0);
        let (mut st_ep, ep_reqs) = step(
            Some(st_ep),
            reply_ok(
                ep_entry.id,
                r#"{"/text":"=== page 22 ===\nOutline figure only\n=== page 23 ===\nLand figure only\n"}"#,
            ),
        )?;
        assert!(
            ep_reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "failed pin-ep-cite on vision host must request pin-page-image: {ep_reqs:?}"
        );
        assert_eq!(st_ep.pin_image_pages, vec![22, 23]);
        st_ep.pin_images = vec!["blob:img22".into(), "blob:img23".into()];
        st_ep.pin_page_image_read = true;
        let pin_page = "=== page 3 ===\nPin  Name  Type  Description\n1  VIN  P  Main power supply input\n2  GND  P  Power ground return\n";
        let cite_reqs = pins::handle_cite(&mut st_ep, pin_page, true);
        let decs: Vec<_> = cite_reqs
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_vin = decs
            .iter()
            .find(|d| d.id == "pin/1")
            .ok_or("missing pin/1")?;
        let d_ep = decs
            .iter()
            .find(|d| d.id == "pin/EP")
            .ok_or("missing pin/EP")?;
        assert_eq!(d_vin.status, Status::Settled);
        assert_eq!(d_vin.answer.as_ref().map(|a| a.by.as_str()), Some("model"));
        assert_eq!(d_ep.status, Status::Unverified);
        assert_eq!(
            d_ep.answer.as_ref().map(|a| a.by.as_str()),
            Some("page_image")
        );

        // 3. `1955` `package/code` unverified warning: distinguishes sparse-searchable text from
        //    image-only page and emits `package.code_unverified` flag!
        let mut st_1955 = started("Nexperia BAT54K")?;
        st_1955.host_vision = true;
        st_1955.pages = Pages {
            document: "bat54.pdf".into(),
            pin_table: 2,
            drawing: 5,
            ..Pages::default()
        };
        st_1955.code = "SOT883".into();
        st_1955.terminals = 2;
        st_1955.attempts_code = 3;
        st_1955.attempt = 1;
        st_1955.open.clear();
        let v_entry = open(&mut st_1955, "verify", 0);
        let sparse_drawing = "=== page 5 ===\nPackage outline\nDimensions in mm (see figure)\nAll tolerances +/-0.05 mm\n";
        let view = json(&BTreeMap::from([("/text", sparse_drawing)]));
        let (st_after, reqs) = step(Some(st_1955), reply_ok(v_entry.id, &view))?;
        let recorded = reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected package/code decision")?;
        assert!(
            recorded.answer.as_ref().is_some_and(|a| a
                .verified
                .iter()
                .any(|c| c.by == "written-on-page"
                    && !c.ok
                    && c.note.contains("sparse searchable text"))),
            "sparse-searchable drawing must be distinguished from image-only page: {recorded:?}"
        );
        assert!(
            st_after
                .review_notes
                .iter()
                .any(|n| n.code == "package.code_unverified" && n.message.contains("SOT883")),
            "unverified package/code must emit package.code_unverified flag: {:?}",
            st_after.review_notes
        );

        // 4. `State::flag` caps raised to 16 entries (17th is `review.truncated`) and 384-byte message.
        let mut st_cap = started("CapPart")?;
        let msg_300 = "x".repeat(300);
        for i in 0..18 {
            st_cap.flag("test.note", Some(i.to_string()), msg_300.clone());
        }
        assert_eq!(st_cap.review_notes.len(), 17);
        assert_eq!(st_cap.review_notes[0].message.len(), 300);
        assert_eq!(st_cap.review_notes[16].code, "review.truncated");
        Ok(())
    }

    #[test]
    fn rc3_2_drawn_check_verifies_printed_bounds_and_state_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.to_string(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. Must Fix #1: min/max range without printed nominal checks printed endpoints
        //    (1.1 mm and 1.3 mm, NOT midpoint 1.2 mm), while `2.5 ± 0.1 mm` checks 2.5 mm.
        let mut st = started("BoundsPart")?;
        st.pages = Pages {
            document: "bounds.pdf".into(),
            drawing: 5,
            ..Pages::default()
        };
        st.generator = "no-lead".into();
        st.values = "blob:vals".into();
        st.lengths = vec!["body_width".into(), "body_length".into()];
        st.family = Some(forms::Family {
            generator: "no-lead".into(),
            required: vec!["body_width".into(), "body_length".into()],
            ..forms::Family::default()
        });
        st.attempts_values = 3;
        st.attempt = 1;
        st.open.clear();
        let params_entry = open(&mut st, "params", 0);
        let params_view = r#"{"/params":{
            "body_width": {"min": "1.1 mm", "max": "1.3 mm"},
            "body_length": "2.5 ± 0.1 mm"
        }}"#;
        let (st, reqs) = step(Some(st), reply_ok(params_entry.id, params_view))?;
        assert_eq!(
            st.read_params.get("body_width"),
            Some(&lengths::Param::Whole(1_200_000)),
            "midpoint still sent to generator"
        );
        assert_eq!(
            st.drawn_bounds.get("body_width"),
            Some(&[1_100_000, 1_300_000]),
            "range without nominal must record printed [min, max] bounds"
        );
        assert!(
            !st.drawn_bounds.contains_key("body_length"),
            "± tolerance has printed nominal and must not enter drawn_bounds"
        );
        let stated_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected stated Data request: {reqs:?}"))?;
        let (st, reqs) = step(Some(st), reply_ok(stated_id, r#"{"/stated":{}}"#))?;
        assert!(
            st.drawn_check.contains(&("body_width".into(), 1_100_000))
                && st.drawn_check.contains(&("body_width".into(), 1_300_000)),
            "drawn_check must check printed min and max endpoints: {:?}",
            st.drawn_check
        );
        assert!(
            !st.drawn_check.contains(&("body_width".into(), 1_200_000)),
            "drawn_check must NOT check unprinted midpoint 1.2 mm: {:?}",
            st.drawn_check
        );
        assert!(
            st.drawn_check.contains(&("body_length".into(), 2_500_000)),
            "± tolerance must check printed nominal 2.5 mm: {:?}",
            st.drawn_check
        );
        let drawn_ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(drawn_ids.len(), 3, "expected 3 drawn value_on_page calls");
        // Fail both endpoints of body_width with identical generic words and pass body_length:
        // messages must distinguish both endpoints without duplicate lines and retry clears drawn state.
        let mut cur = st;
        let mut last_reqs = Vec::new();
        for call_id in drawn_ids {
            let is_body_length = cur
                .open
                .iter()
                .find(|o| o.id == call_id)
                .and_then(|o| cur.drawn_check.get(o.sheet as usize))
                .is_some_and(|(k, _)| k == "body_length");
            let reply = if is_body_length {
                r#"{"/found":true,"/page_text":"text","/matches/*/words":["2.5"]}"#
            } else {
                r#"{"/found":false,"/page_text":"text","/words":"not on page 5"}"#
            };
            let (next_st, reqs) = step(Some(cur), reply_ok(call_id, reply))?;
            cur = next_st;
            last_reqs = reqs;
        }
        assert!(
            last_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package-values")),
            "missing drawn endpoints must retry values: {last_reqs:?}"
        );
        assert_eq!(
            cur.not_printed.len(),
            2,
            "both failed endpoints listed distinctly: {:?}",
            cur.not_printed
        );
        assert!(
            cur.not_printed.iter().any(|m| m.contains("1.1 mm"))
                && cur.not_printed.iter().any(|m| m.contains("1.3 mm")),
            "refusal messages must include formatted endpoint values: {:?}",
            cur.not_printed
        );
        assert!(cur.drawn_check.is_empty() && cur.drawn_bounds.is_empty());

        // 2. Should Fix #1: stage-transition state pruning clears package/pin/rule scratch fields
        //    and serde skips them when empty while round-tripping cleanly.
        let mut pr = started("PrunePart")?;
        pr.pages = Pages {
            document: "prune.pdf".into(),
            pin_table: 3,
            ..Pages::default()
        };
        pr.package_id = 42;
        pr.param_list = "body_width: 3 mm".into();
        pr.lengths = vec!["body_width".into()];
        pr.printed.insert("pitch".into(), "0.5 mm".into());
        pr.not_printed.push("x".into());
        pr.unchecked.push("y".into());
        pr.drawn_check.push(("body_width".into(), 1_100_000));
        pr.drawn_bounds
            .insert("body_width".into(), [1_100_000, 1_300_000]);
        let _ = pins::start(&mut pr);
        assert!(pr.param_list.is_empty());
        assert!(pr.lengths.is_empty());
        assert!(pr.printed.is_empty());
        assert!(pr.not_printed.is_empty());
        assert!(pr.unchecked.is_empty());
        assert!(pr.drawn_check.is_empty());
        assert!(pr.drawn_bounds.is_empty());

        pr.peripherals_sent
            .insert("SPI1".into(), pins::PeripheralTrack::default());
        pr.peripherals_pending
            .push(("SPI1".into(), pins::PeripheralTrack::default()));
        pr.committed_pins.push(("1".into(), "PA0".into(), false));
        let mut seen = pins::Seen::default();
        seen.number = "1".into();
        seen.name = "PA0".into();
        pr.chunk_rows.push(seen);
        pr.fn_texts.push("blob:fn".into());
        pr.fn_found.push(true);
        pr.pin_edit = "{}".into();
        pr.pin_answer = "blob:ans".into();
        pr.type_map.insert("I".into(), vec!["input".into()]);
        pr.fn_map.insert("I".into(), vec!["input".into()]);
        pr.role_kinds
            .insert("spi".into(), pins::RoleKind::default());
        let _ = pins::counted(&mut pr);
        assert!(pr.peripherals_sent.is_empty());
        assert!(pr.peripherals_pending.is_empty());
        assert!(pr.committed_pins.is_empty());
        assert!(pr.chunk_rows.is_empty());
        assert!(pr.fn_texts.is_empty());
        assert!(pr.fn_found.is_empty());
        assert!(pr.pin_edit.is_empty());
        assert!(pr.pin_answer.is_empty());

        let _ = pins::finish(&mut pr, "read", "done");
        assert!(pr.type_map.is_empty());
        assert!(pr.fn_map.is_empty());
        assert!(pr.role_kinds.is_empty());

        pr.rules
            .templates
            .insert("strapping".into(), rules::Template::default());
        let _ = next(&mut pr, Some(Stage::Rules));
        assert!(pr.rules.templates.is_empty());

        let encoded = json(&pr);
        for omitted in [
            "\"param_list\"",
            "\"lengths\"",
            "\"printed\"",
            "\"not_printed\"",
            "\"unchecked\"",
            "\"drawn_check\"",
            "\"drawn_bounds\"",
            "\"type_map\"",
            "\"fn_map\"",
            "\"role_kinds\"",
            "\"chunk_rows\"",
            "\"fn_texts\"",
            "\"fn_found\"",
            "\"pin_edit\"",
            "\"pin_answer\"",
            "\"templates\"",
        ] {
            assert!(
                !encoded.contains(omitted),
                "empty pruned field {omitted} must be skipped during serialization"
            );
        }
        let decoded_back: State = codec::read(encoded.as_bytes(), limits::STATE_BYTES)
            .map_err(|e| format!("state round-trip failed: {e}"))?;
        assert_eq!(decoded_back.part, pr.part);
        Ok(())
    }

    #[test]
    fn g5b_pages_revise_offers_page_image_and_escalates_post_exhaustion()
    -> Result<(), Box<dyn std::error::Error>> {
        let real_table = "=== page 4 ===\nPin  Name   Type  Description\n1    VCC    P     Supply\n2    GND    P     Ground\n3    OUT    O     Output\n4    IN     I     Input\n";

        let make_state = |vision: bool| -> Result<State, String> {
            let mut st = started("TI SN74HCT574DWR")?;
            st.host_vision = vision;
            st.code = "SOIC-20".into();
            st.terminals = 4;
            st.attempts_pins = 2;
            st.chunk_attempt = 1;
            st.table_asks = 1;
            st.pages.document = "sn74hct574.pdf".into();
            st.pages.pin_table = 4;
            st.pin_text = "blob:p4".into();
            st.sheets = vec![Sheet {
                title: "sn74hct574.pdf".into(),
                pages: 24,
            }];
            let make_seen = |number: &str, name: &str, code: &str, dir: &str| {
                let mut s = pins::Seen::default();
                s.number = number.into();
                s.name = name.into();
                s.code = code.into();
                s.labels = vec![name.into()];
                s.directions = vec![dir.into()];
                s.page = Some(4);
                s
            };
            st.chunk_rows = vec![
                make_seen("1", "VCC", "P", "power_input"),
                make_seen("2", "GND", "P", "power_input"),
                make_seen("3", "VOUT", "O", "output"),
                make_seen("4", "IN", "I", "input"),
            ];
            st.open.clear();
            Ok(st)
        };

        // 1. Attempts 1..=attempts_pins stay strictly text-verified (NEVER call assist.document_page!).
        let mut st = make_state(true)?;
        let reqs_a1 = pins::handle_cite(&mut st, real_table, true);
        assert!(
            !reqs_a1.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "attempt 1 mismatch must NEVER fall back to assist.document_page: {reqs_a1:?}"
        );
        assert!(
            reqs_a1
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table"))
        );
        assert_eq!(st.chunk_attempt, 2);

        // 2. On exhaustion (attempt 2 == attempts_pins), `pages/revise` offers 3rd candidate `"page_image"`
        //    when `host_vision == true`, and omits it when `host_vision == false`.
        let reqs_rev = pins::handle_cite(&mut st, real_table, true);
        let (rev_id, rev_dec) = reqs_rev
            .iter()
            .find_map(|r| match r {
                Request::Decide { id, decision, .. } if decision.id == "pages/revise" => {
                    Some((*id, decision.clone()))
                }
                _ => None,
            })
            .ok_or_else(|| format!("expected pages/revise on attempt exhaustion: {reqs_rev:?}"))?;
        assert!(
            rev_dec.candidates.iter().any(|c| c.value == "page_image"
                && c.title == "Read pin names from rendered page image (stored as unverified; requires visual confirmation)"),
            "vision host pages/revise must offer page_image candidate: {:?}",
            rev_dec.candidates
        );

        let mut st_nv = make_state(false)?;
        st_nv.chunk_attempt = 2;
        let reqs_nv = pins::handle_cite(&mut st_nv, real_table, true);
        let nv_dec = reqs_nv
            .iter()
            .find_map(|r| match r {
                Request::Decide { decision, .. } if decision.id == "pages/revise" => Some(decision),
                _ => None,
            })
            .ok_or("expected pages/revise on non-vision host")?;
        assert!(
            !nv_dec.candidates.iter().any(|c| c.value == "page_image"),
            "non-vision host must NOT offer page_image candidate"
        );

        // 3. Answering `"page_image"` records `pages/revise` with respondent(actor), sets
        //    `pin_page_image_forced = true`, and requests `assist.document_page` for page 4.
        let (st_esc, reqs_esc) = step(
            Some(st),
            Event::Answer {
                id: rev_id,
                action: "choose".into(),
                values: r#"{"value":"page_image"}"#.into(),
                actor: "person".into(),
            },
        )?;
        assert!(st_esc.pin_page_image_forced);
        assert_eq!(st_esc.pin_image_pages, vec![4]);
        assert!(st_esc.pin_images.is_empty());
        assert!(!st_esc.pin_page_image_read);
        let recorded_rev = reqs_esc
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .find(|d| d.id == "pages/revise")
            .ok_or("missing recorded pages/revise decision")?;
        assert_eq!(
            recorded_rev.answer.as_ref().map(|a| a.by.as_str()),
            Some("person")
        );
        assert_eq!(
            recorded_rev.answer.as_ref().map(|a| a.value.as_str()),
            Some("page_image")
        );
        let img_id = reqs_esc
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_page" && params.contains("\"page\":4") => Some(*id),
                _ => None,
            })
            .ok_or_else(|| {
                format!("expected assist.document_page after page_image answer: {reqs_esc:?}")
            })?;

        let (mut st_img, reqs_img) = step(
            Some(st_esc),
            Event::Reply {
                id: img_id,
                handle: "blob:p4_img".into(),
                view: "{}".into(),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            reqs_img.iter().any(|r| matches!(r, Request::Model { prompt, context, .. } if prompt == "pin-table" && context.iter().any(|c| c == "blob:p4_img"))),
            "expected pin-table model step with rendered page 4 image: {reqs_img:?}"
        );

        // 4. After image read, `handle_cite` keeps text-matching rows Settled while marking
        //    the unmatched diagram/erratum row `Unverified` / `page_image` (`ok: false`).
        st_img.pin_page_image_read = true;
        let reqs_done = pins::handle_cite(&mut st_img, real_table, true);
        assert!(st_img.any_pin_page_image);
        assert!(
            st_img
                .review_notes
                .iter()
                .any(|n| n.code == "pin.page_image")
        );
        let decs: Vec<_> = reqs_done
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_vcc = decs
            .iter()
            .find(|d| d.id == "pin/1")
            .ok_or("missing pin/1")?;
        let d_vout = decs
            .iter()
            .find(|d| d.id == "pin/3")
            .ok_or("missing pin/3")?;
        assert_eq!(d_vcc.status, Status::Settled);
        assert_eq!(d_vcc.answer.as_ref().map(|a| a.by.as_str()), Some("model"));
        assert_eq!(d_vout.status, Status::Unverified);
        assert!(d_vout.answer.as_ref().is_some_and(|a| {
            a.by == "page_image"
                && a.confidence == Confidence::Low
                && a.verified.iter().any(|v| v.by == "page_image" && !v.ok)
        }));

        // 5. `pins::start` and revising to a new page range both clear `pin_page_image_forced`.
        st_img.package_id = 1;
        let _ = pins::start(&mut st_img);
        assert!(!st_img.pin_page_image_forced);

        let mut st_clear = make_state(true)?;
        st_clear.pin_page_image_forced = true;
        let rev_entry = open(&mut st_clear, "pages-revise", 0);
        let (st_revised, _) = step(
            Some(st_clear),
            Event::Answer {
                id: rev_entry.id,
                action: "choose".into(),
                values: r#"{"value":"5-6"}"#.into(),
                actor: "agent".into(),
            },
        )?;
        assert!(!st_revised.pin_page_image_forced);
        assert_eq!(st_revised.pages.pin_table, 5);
        assert_eq!(st_revised.pages.pin_table_last, 6);
        Ok(())
    }

    #[test]
    fn g7b_preset_drawn_check_verifies_printed_bounds_and_extents()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.to_string(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. Preset run (`family: None`, `preset: "gull-wing-soic-16-3.9"`) MUST populate
        //    `drawn_check` with printed min/max (`3.8` and `4.07`, NOT midpoint `3.935`) and
        //    printed inner/outer extents (`4.00` and `6.20`, NOT midpoint `5.10`), and refuse
        //    when `4.07` is not printed on the drawing page!
        let mut st = started("SOIC16Preset")?;
        st.pages = Pages {
            document: "soic16.pdf".into(),
            drawing: 7,
            land_pattern: 8,
            ..Pages::default()
        };
        st.generator = "gull-wing".into();
        st.preset = "gull-wing-soic-16-3.9".into();
        st.family = None;
        st.values = "blob:vals".into();
        st.lengths = vec!["body_width".into(), "land_row_span".into()];
        st.attempts_values = 3;
        st.attempt = 1;
        st.open.clear();
        let params_entry = open(&mut st, "params", 0);
        let params_view = r#"{"/params":{
            "body_width": {"min": "3.8 mm", "max": "4.07 mm"},
            "land_row_span": {"inner": "4.00 mm", "outer": "6.20 mm"}
        }}"#;
        let (st, reqs) = step(Some(st), reply_ok(params_entry.id, params_view))?;
        assert_eq!(
            st.drawn_bounds.get("body_width"),
            Some(&[3_800_000, 4_070_000])
        );
        assert_eq!(
            st.drawn_bounds.get("land_row_span"),
            Some(&[4_000_000, 6_200_000])
        );

        let stated_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected stated Data request: {reqs:?}"))?;
        let (st, reqs) = step(Some(st), reply_ok(stated_id, r#"{"/stated":{}}"#))?;
        assert!(
            st.drawn_check.contains(&("body_width".into(), 3_800_000))
                && st.drawn_check.contains(&("body_width".into(), 4_070_000)),
            "preset drawn_check must check printed 3.8 and 4.07 mm endpoints: {:?}",
            st.drawn_check
        );
        assert!(
            !st.drawn_check.contains(&("body_width".into(), 3_935_000)),
            "preset drawn_check must NOT check unprinted midpoint 3.935 mm: {:?}",
            st.drawn_check
        );
        assert!(
            st.drawn_check
                .contains(&("land_row_span".into(), 4_000_000))
                && st
                    .drawn_check
                    .contains(&("land_row_span".into(), 6_200_000)),
            "preset drawn_check must check printed inner/outer extents: {:?}",
            st.drawn_check
        );
        assert!(
            !st.drawn_check
                .contains(&("land_row_span".into(), 5_100_000)),
            "preset drawn_check must NOT check derived midpoint 5.10 mm: {:?}",
            st.drawn_check
        );

        let drawn_ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(drawn_ids.len(), 4, "expected 4 drawn value_on_page calls");

        let mut cur = st;
        let mut last_reqs = Vec::new();
        for call_id in drawn_ids {
            let is_407 = cur
                .open
                .iter()
                .find(|o| o.id == call_id)
                .and_then(|o| cur.drawn_check.get(o.sheet as usize))
                .is_some_and(|(k, nm)| k == "body_width" && *nm == 4_070_000);
            let reply = if is_407 {
                r#"{"/found":false,"/page_text":"text","/words":"not on page 7"}"#
            } else {
                r#"{"/found":true,"/page_text":"text","/matches/*/words":["3.8"]}"#
            };
            let (next_st, reqs) = step(Some(cur), reply_ok(call_id, reply))?;
            cur = next_st;
            last_reqs = reqs;
        }
        assert!(
            last_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package-values")),
            "unprinted 4.07 mm on preset run must refuse back to package-values: {last_reqs:?}"
        );
        assert!(
            cur.not_printed.iter().any(|m| m.contains("4.07 mm")),
            "refusal must name missing 4.07 mm endpoint: {:?}",
            cur.not_printed
        );

        // 2. Preset run with no drawing page (`drawing == 0`) must NOT emit page 0 lookups.
        let mut st_nodraw = started("NoDrawPreset")?;
        st_nodraw.pages = Pages {
            document: "nodraw.pdf".into(),
            drawing: 0,
            ..Pages::default()
        };
        st_nodraw.generator = "gull-wing".into();
        st_nodraw.preset = "gull-wing-soic-16-3.9".into();
        st_nodraw.family = None;
        st_nodraw.values = "blob:vals".into();
        st_nodraw.lengths = vec!["body_width".into()];
        st_nodraw.open.clear();
        let p_entry = open(&mut st_nodraw, "params", 0);
        let (st_nodraw, reqs) = step(
            Some(st_nodraw),
            reply_ok(p_entry.id, r#"{"/params":{"body_width":"3.9 mm"}}"#),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request")?;
        let (st_nodraw, reqs) = step(Some(st_nodraw), reply_ok(s_id, r#"{"/stated":{}}"#))?;
        assert!(
            st_nodraw.drawn_check.is_empty(),
            "drawing == 0 must not populate drawn_check: {:?}",
            st_nodraw.drawn_check
        );
        assert!(
            !reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.value_on_page")
            ),
            "drawing == 0 must not emit value_on_page calls: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn g7a2_gull_wing_overall_height_max_without_body_height_passes_zero_to_generator()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.to_string(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. VSSOP with `overall_height_max: "0.9 mm"` and omitted `body_height`:
        //    passes `"body_height":0` to generator WITHOUT adding `body_height` to
        //    `state.read_params` or `state.drawn_check`!
        let mut st = started("TI VSSOP8")?;
        st.pages = Pages {
            document: "vssop8.pdf".into(),
            drawing: 4,
            ..Pages::default()
        };
        st.generator = "gull-wing".into();
        st.preset = "gull-wing-vssop-8-3.0".into();
        st.family = None;
        st.values = "blob:vssop".into();
        st.lengths = vec![
            "overall_height_max".into(),
            "body_height".into(),
            "body_width".into(),
        ];
        st.attempts_values = 3;
        st.attempt = 1;
        st.open.clear();

        let p_entry = open(&mut st, "params", 0);
        let (st, reqs) = step(
            Some(st),
            reply_ok(
                p_entry.id,
                r#"{"/params":{"overall_height_max":"0.9 mm","body_width":"3.0 mm"}}"#,
            ),
        )?;
        assert!(
            !st.read_params.contains_key("body_height"),
            "body_height must NOT be added to state.read_params: {:?}",
            st.read_params
        );
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request")?;
        let (mut st, reqs) = step(Some(st), reply_ok(s_id, r#"{"/stated":{}}"#))?;
        assert!(
            !st.drawn_check.iter().any(|(k, _)| k == "body_height"),
            "body_height: 0 must NOT be added to state.drawn_check: {:?}",
            st.drawn_check
        );
        assert!(
            st.drawn_check
                .contains(&("overall_height_max".into(), 900_000))
        );
        assert!(st.drawn_check.contains(&("body_width".into(), 3_000_000)));

        let check_ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(check_ids.len(), 2);
        let mut last_reqs = Vec::new();
        for cid in check_ids {
            let (next_st, next_reqs) = step(
                Some(st),
                reply_ok(
                    cid,
                    r#"{"/found":true,"/page_text":"text","/matches/*/words":["0.9"]}"#,
                ),
            )?;
            st = next_st;
            last_reqs = next_reqs;
        }
        let make_params = last_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call { entry, params, .. } if entry == "library.generate_part" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .ok_or_else(|| format!("expected library.generate_part call: {last_reqs:?}"))?;
        assert!(
            make_params.contains("\"overall_height_max\":900000"),
            "must pass overall_height_max: {make_params}"
        );
        assert!(
            make_params.contains("\"body_height\":0"),
            "must pass body_height: 0 so gull-wing derives body_height: {make_params}"
        );

        // 2. When `body_height` IS explicitly supplied, keep the supplied value.
        let mut st_explicit = started("TI VSSOP8 Explicit")?;
        st_explicit.generator = "gull-wing".into();
        st_explicit.preset = "gull-wing-vssop-8-3.0".into();
        st_explicit
            .read_params
            .insert("overall_height_max".into(), lengths::Param::Whole(900_000));
        st_explicit
            .read_params
            .insert("body_height".into(), lengths::Param::Whole(750_000));
        let Request::Call {
            params: explicit_params,
            ..
        } = make_call(&st_explicit, 1, false)
        else {
            return Err("expected Call from make_call".into());
        };
        assert!(
            explicit_params.contains("\"body_height\":750000"),
            "explicit body_height must not be overwritten: {explicit_params}"
        );
        Ok(())
    }

    #[test]
    fn rc2_preset_drawn_check_board_params_spread_outer_span_and_artwork_lp()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply_ok = |id: u32, view: &str| Event::Reply {
            id,
            handle: String::new(),
            view: view.to_string(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. `board_mask_expansion_nm` and derived `overall_height_max == body_height_max + standoff_max`
        //    are skipped; `drawing + 1` via `elsewhere` passes two-page ST spreads (p. 98 -> p. 99).
        let mut st = started("STM32Spread")?;
        st.pages = Pages {
            document: "stm32.pdf".into(),
            drawing: 98,
            land_pattern: 100,
            ..Pages::default()
        };
        st.generator = "gull-wing".into();
        st.preset = "gull-wing-lqfp-48-7x7-0.5".into();
        st.family = None;
        st.values = "blob:vals".into();
        st.lengths = vec![
            "board_mask_expansion_nm".into(),
            "body_height_max".into(),
            "standoff".into(),
            "overall_height_max".into(),
            "body_width".into(),
        ];
        st.attempts_values = 3;
        st.attempt = 1;
        st.open.clear();
        let p_entry = open(&mut st, "params", 0);
        let (st, reqs) = step(
            Some(st),
            reply_ok(
                p_entry.id,
                r#"{"/params":{
                    "board_mask_expansion_nm": "0.03 mm",
                    "body_height_max": "1.50 mm",
                    "standoff": {"min": "0.05 mm", "max": "0.15 mm"},
                    "overall_height_max": "1.65 mm",
                    "body_width": "7.00 mm"
                }}"#,
            ),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request")?;
        let (mut cur, reqs) = step(Some(st), reply_ok(s_id, r#"{"/stated":{}}"#))?;
        assert!(
            !cur.drawn_check
                .iter()
                .any(|(k, _)| k == "board_mask_expansion_nm"),
            "board_* rule param must not enter drawn_check: {:?}",
            cur.drawn_check
        );
        assert!(
            !cur.drawn_check
                .iter()
                .any(|(k, _)| k == "overall_height_max"),
            "exact derived overall_height_max (1.50 + 0.15 = 1.65) must not fail drawn_check: {:?}",
            cur.drawn_check
        );
        let ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        let mut last_reqs = Vec::new();
        for cid in ids {
            // Simulate p. 98 outline missing value, but p. 99 (drawing + 1) present in `elsewhere`!
            let (next_st, next_reqs) = step(
                Some(cur),
                reply_ok(
                    cid,
                    r#"{"/found":false,"/page_text":"text","/elsewhere":[99],"/words":"page 98 does not print it"}"#,
                ),
            )?;
            cur = next_st;
            last_reqs = next_reqs;
        }
        assert!(
            last_reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.generate_part")
            ),
            "drawing + 1 spread via elsewhere must proceed to library.generate_part: {last_reqs:?}"
        );

        // 2. `land_span` outer-span fallback (`2.2 + 1.0 = 3.2 mm` on 0087/0817 p. 17).
        let mut st_span = started("TSOT26Outer")?;
        st_span.pages = Pages {
            document: "tsot26.pdf".into(),
            drawing: 17,
            land_pattern: 17,
            ..Pages::default()
        };
        st_span.generator = "tabbed".into();
        st_span.preset = "tabbed-sot-23-6".into();
        st_span.family = None;
        st_span.values = "blob:vals".into();
        st_span.lengths = vec!["land_length".into(), "land_span".into()];
        st_span.attempts_values = 3;
        st_span.attempt = 1;
        st_span.open.clear();
        let p_entry = open(&mut st_span, "params", 0);
        let (st_span, reqs) = step(
            Some(st_span),
            reply_ok(
                p_entry.id,
                r#"{"/params":{"land_length":"1.00 mm","land_span":"2.20 mm"}}"#,
            ),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request")?;
        let (mut cur, reqs) = step(Some(st_span), reply_ok(s_id, r#"{"/stated":{}}"#))?;
        let ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        let mut outer_id = None;
        for cid in ids {
            let is_span = cur
                .open
                .iter()
                .find(|o| o.id == cid)
                .and_then(|o| cur.drawn_check.get(o.sheet as usize))
                .is_some_and(|(k, _)| k == "land_span");
            let reply = if is_span {
                r#"{"/found":false,"/page_text":"text","/words":"page 17 does not print it"}"#
            } else {
                r#"{"/found":true,"/page_text":"text","/matches/*/words":["Y 1.000"]}"#
            };
            let (next_st, next_reqs) = step(Some(cur), reply_ok(cid, reply))?;
            cur = next_st;
            for r in next_reqs {
                if let Request::Call {
                    id, entry, params, ..
                } = r
                    && entry == "library.value_on_page"
                {
                    assert!(
                        params.contains("\"3.2\""),
                        "outer-span fallback must check 2.2 + 1.0 = 3.2 mm: {params}"
                    );
                    outer_id = Some(id);
                }
            }
        }
        let oid = outer_id.ok_or("expected drawn-outer fallback call")?;
        let (_, last_reqs) = step(
            Some(cur),
            reply_ok(
                oid,
                r#"{"/found":true,"/page_text":"text","/matches/*/words":["Y1 3.200"]}"#,
            ),
        )?;
        assert!(
            last_reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.generate_part")
            ),
            "verified outer span Y1 = 3.200 mm must proceed to generate_part: {last_reqs:?}"
        );

        // 3. ST artwork recommended-footprint on separate `land_pattern` page (0 of land_length +
        //    land_outer_span printed on lp) moves land_* to unchecked while keeping body_* strict.
        let mut st_lp = started("STArtworkLP")?;
        st_lp.pages = Pages {
            document: "stm32.pdf".into(),
            drawing: 82,
            land_pattern: 83,
            ..Pages::default()
        };
        st_lp.generator = "gull-wing".into();
        st_lp.preset = "gull-wing-lqfp-64-10x10-0.5".into();
        st_lp.family = None;
        st_lp.values = "blob:vals".into();
        st_lp.lengths = vec![
            "body_width".into(),
            "land_length".into(),
            "land_outer_span".into(),
            "land_width".into(),
        ];
        st_lp.attempts_values = 3;
        st_lp.attempt = 1;
        st_lp.open.clear();
        let p_entry = open(&mut st_lp, "params", 0);
        let (st_lp, reqs) = step(
            Some(st_lp),
            reply_ok(
                p_entry.id,
                r#"{"/params":{
                    "body_width": "10.00 mm",
                    "land_length": "1.20 mm",
                    "land_outer_span": "12.70 mm",
                    "land_width": "0.30 mm"
                }}"#,
            ),
        )?;
        let s_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("expected stated request")?;
        let (mut cur, reqs) = step(Some(st_lp), reply_ok(s_id, r#"{"/stated":{}}"#))?;
        let ids: Vec<u32> = reqs
            .iter()
            .filter_map(|r| match r {
                Request::Call { id, entry, .. } if entry == "library.value_on_page" => Some(*id),
                _ => None,
            })
            .collect();
        let mut last_reqs = Vec::new();
        for cid in ids {
            let is_body = cur
                .open
                .iter()
                .find(|o| o.id == cid)
                .and_then(|o| cur.drawn_check.get(o.sheet as usize))
                .is_some_and(|(k, _)| k == "body_width");
            let reply = if is_body {
                r#"{"/found":true,"/page_text":"text","/matches/*/words":["10.000"]}"#
            } else {
                r#"{"/found":false,"/page_text":"text","/words":"page 83 does not print it"}"#
            };
            let (next_st, next_reqs) = step(Some(cur), reply_ok(cid, reply))?;
            cur = next_st;
            last_reqs = next_reqs;
        }
        assert!(
            last_reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "library.generate_part")
            ),
            "0-of-N artwork land_pattern on separate page must proceed to generate_part: {last_reqs:?}"
        );
        assert_eq!(cur.on_page, "no-text");
        Ok(())
    }
}
