//! Step 3 of the flow: checks, review, publish
//! (`docs/design/decision-engine.md` §7.1). The part is published once,
//! with its manufacturer part number, so step 0 finds it from then on.
//!
//! 1. **The part number and the manufacturer**, decisions with evidence
//!    like every other value: the runs of words of the part's name that the
//!    ordering table (else the title page) prints are the part number's
//!    candidates; the runs of the rest that the pages print are the
//!    manufacturer's. A name is never split by guess: the person confirms
//!    each on the decision card, the printed ones offered first. A name
//!    with no maker in it: the model reads the maker off the cover and
//!    ordering pages, citing a page and the words printed there, and the
//!    words are held to that page ([`MakerRead`]); what is not printed
//!    there goes back to the model. When it finds none, or its attempts
//!    are spent, the person names the maker on a card ([`MAKER_LAYOUT`]):
//!    the run never ends unpublished unasked.
//! 2. **The Part**: `library.draft_part` drafts the manufacturer Part on
//!    the made component, with the confirmed part number.
//! 3. **Checks**: `component.check` of the Part's draft, which is
//!    `component.check_drafts` for its whole publish set: what it must be
//!    published with, and whether any of that cannot publish.
//! 4. **Review**: the report is built by the host from the ledger
//!    (`assist.review_report`), never by the model, and
//!    `library.review_check` holds it against the drafts.
//! 5. **Publish**, the person's: the publish set's check (step 3) is the
//!    preview of what it makes (an ask-class entry has no dry run); the
//!    person publishes on the card, and the publish is one atomic undo step
//!    through the app's own command.
use crate::{Phase, State, answer, ask, decision, end, json, result, verified};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Candidate, Confidence, Decision, Evidence, Outcome, PLACE_CHAT, Refusal, Request, Source,
    Status, Waits,
};

/// The card that asks the person who makes the part
/// (`data/items/maker.json`), when neither its name nor its pages say.
pub const MAKER_LAYOUT: &str = "maker";
/// The longest manufacturer name the person or the model may give.
const MAX_MAKER: usize = 128;
/// The model's prompt and answer schema for the maker.
const MAKER_PROMPT: &str = "maker";

/// The maker the model reads off the pages, while its page is checked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct MakerRead {
    /// The attempts the policy gives (`part.manufacturer`), and this one.
    /// Empty fields are left out of the state, which a step bounds.
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempt: u32,
    /// Why the last answer was refused, for the next request.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The answer in hand: the maker, its page and the words printed there.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub page: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quote: String,
    /// Rendered title/ordering page image handle when `pub-read` returned
    /// no searchable text (image-only PDF).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl MakerRead {
    pub fn new(attempts: u32) -> Self {
        Self {
            attempts,
            ..Self::default()
        }
    }
}
/// One segment of a composed order code derived from a printed ordering scheme.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct SchemeSegment {
    /// Segment text contributed to the canonical order code (e.g. `"STM32"`, `"C"`, `"-"`).
    pub text: String,
    /// Exact verbatim quote from the cited ordering-scheme page defining this segment
    /// (may be omitted ONLY for a literal single-character separator `"-"` or `"/"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quote: String,
    /// Optional human-readable meaning of this segment (e.g. `"48 pins"`, `"LQFP"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub meaning: String,
    /// Optional explicit page number; 0 defaults to the cited ordering page.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub page: u32,
    /// True when this segment was read visually from a rendered page image
    /// (strictly gated on artwork/sparse/OCR-corrupted pages; never settles as High/Settled).
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub from_image: bool,
}

/// Structured composed-scheme submission on `pub-number`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct ComposedScheme {
    #[serde(default)]
    pub segments: Vec<SchemeSegment>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pattern: String,
}

/// Stored provenance entry recording one segment of a composed order code.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct SchemeDerivation {
    pub segment: String,
    pub quote: String,
    pub page: u32,
}

/// Outcome of the early fail-fast admissibility check run immediately after
/// step 1 (`pages` + `read`) before spending 30 steps on package/pins/marking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EarlyOrderingCheck {
    Admissible,
    Inadmissible { page: u32, reason: String },
}

/// The decision kinds of this step, as the manifest declares them.
pub const KIND_NUMBER: &str = "part.number";
pub const KIND_MAKER: &str = "part.manufacturer";
pub const KIND_PUBLISH: &str = "part.publish";

/// The card's value that publishes, and the one that keeps the drafts.
pub const PUBLISH: &str = "publish";
pub const KEEP: &str = "keep";

/// The decision kind of offering the part to a library folder.
pub const KIND_FOLDER: &str = "part.folder";
/// The folder card's values: `folder:<n>` publishes to the n-th folder it
/// offers ([`State::folders`](crate::State)), and `here` keeps the part in
/// this project only.
pub const FOLDER: &str = "folder";
pub const HERE: &str = "here";
/// The folder card's value that creates the person's own library and
/// publishes there.
pub const CREATE: &str = "create";
/// The name of the person's own library (the host's `PERSONAL_LIBRARY`).
const PERSONAL: &str = "My library";
/// Lineage ids the folder preview is given: more than a Part's closure has.
const PREVIEW_LINEAGES: usize = 64;

/// Most candidates one card offers.
const MAX_CANDIDATES: usize = 6;

/// Where the part number is read: the ordering table, else the title page.
fn number_page(state: &State) -> u32 {
    if state.pages.ordering > 0 {
        state.pages.ordering
    } else {
        1
    }
}

/// The last page of the document: the ordering table is followed to its
/// end, and the whole document searched after it, bounded by nothing
/// else. Without an ordering table only the title page is read.
fn last_page(state: &State) -> u32 {
    let first = number_page(state);
    if state.pages.ordering == 0 {
        return first;
    }
    let doc = state.pages.ordering_doc();
    state
        .sheets
        .iter()
        .find(|s| s.title == doc)
        .map_or(first, |s| s.pages)
        .max(first)
}

/// The words of each line of `page` of `text` ([`word`]).
fn lines_of(text: &str, page: u32) -> Vec<Vec<String>> {
    let mut on = false;
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(number) = line
            .trim()
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok())
        {
            on = number == page;
            continue;
        }
        if on {
            let words: Vec<String> = line
                .split_whitespace()
                .map(word)
                .filter(|w| !w.is_empty())
                .collect();
            if !words.is_empty() {
                out.push(words);
            }
        }
    }
    out
}

/// What kind of value a word is: a number (`n`), a code of letters and
/// digits (`c`: a part number, a package) or a word of letters (`w`).
fn class(word: &str) -> char {
    let digits = word.chars().any(|c| c.is_ascii_digit());
    let letters = word.chars().any(char::is_alphabetic);
    match (digits, letters) {
        (true, true) => 'c',
        (true, false) => 'n',
        _ => 'w',
    }
}

/// A line's shape: its words' kinds in order, a run of words as one (a
/// packing called "tape and reel" or "tube" is one column).
pub(crate) fn shape(line: &[String]) -> String {
    let mut out = String::new();
    for w in line {
        let c = class(w);
        if !(c == 'w' && out.ends_with('w')) {
            out.push(c);
        }
    }
    out
}

/// The ordering table on its first page: the shape most of its rows share
/// (at least two lines, each with a code: an orderable number) and the
/// line above the first of them, its header. `None` when the page holds
/// no such rows (its text is not laid out as lines).
fn table_of(lines: &[Vec<String>]) -> Option<(String, Vec<String>)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for line in lines.iter().filter(|l| l.len() >= 2) {
        let s = shape(line);
        if !s.contains('c') {
            continue;
        }
        match counts.iter_mut().find(|(k, _)| *k == s) {
            Some((_, n)) => *n += 1,
            None => counts.push((s, 1)),
        }
    }
    let (rows, _) = counts
        .into_iter()
        .filter(|(_, n)| *n >= 2)
        .max_by_key(|(_, n)| *n)?;
    let first = lines.iter().position(|l| shape(l) == rows)?;
    let header = first
        .checked_sub(1)
        .and_then(|k| lines.get(k))
        .cloned()
        .unwrap_or_default();
    Some((rows, header))
}

/// Whether the page of `lines` carries the ordering table on: it repeats
/// its header line, or holds a row of its shape.
fn continues(lines: &[Vec<String>], state: &State) -> bool {
    !state.table_rows.is_empty()
        && lines.iter().any(|l| {
            (!state.table_header.is_empty() && *l == state.table_header)
                || shape(l) == state.table_rows
        })
}

/// Review-only evidence locations that must NEVER auto-settle via
/// `single_verified` or emit an automatic `recommended` choice (so headless
/// `--accept-recommended` runs stop for explicit human confirmation).
const UNLABELLED_NUMERIC_LOCATION: &str = "unlabelled number on page (confirm identity)";
const NON_MPN_LABEL_LOCATION: &str = "non-part-number field on page (confirm identity)";
const NON_IDENTITY_COLUMN_LOCATION: &str =
    "non-order-code column in ordering table (confirm identity)";
const MARKING_RESOLVED_LOCATION: &str =
    "ordering table (matched marking; confirm orderable part number)";
const PACKAGE_MISMATCH_LOCATION: &str =
    "ordering table (package conflicts with drafted package; confirm identity)";
const FALLBACK_REVIEW_LOCATION: &str = "page text outside ordering table (confirm identity)";
const ORDERING_SCHEME_LOCATION: &str =
    "ordering scheme on page (submit scheme segments to verify composed code)";
const PARTIAL_CODE_LOCATION: &str =
    "partial match on page (other digit-bearing tokens unmatched; confirm identity)";

fn is_review_only_location(location: &str) -> bool {
    matches!(
        location,
        UNLABELLED_NUMERIC_LOCATION
            | NON_MPN_LABEL_LOCATION
            | NON_IDENTITY_COLUMN_LOCATION
            | MARKING_RESOLVED_LOCATION
            | PACKAGE_MISMATCH_LOCATION
            | FALLBACK_REVIEW_LOCATION
            | ORDERING_SCHEME_LOCATION
            | PARTIAL_CODE_LOCATION
    ) || location.contains("visual review")
}

/// Classification of the label immediately preceding a candidate match on the
/// same line (within the closest preceding tokens).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LabelKind {
    PositiveIdentity,
    NonMpnMetadata,
    None,
}

/// Inspect the closest tokens before `match_start` on `line_words` to see
/// whether the match sits directly under a positive part/order-number label
/// (e.g. `Part Number`, `SPN`, `Order Code`) or a non-MPN metadata label
/// (e.g. `Document number`, `Table`, `Figure`, `Revision`, `Page`).
fn label_before(line_words: &[String], match_start: usize) -> LabelKind {
    let before = &line_words[..match_start.min(line_words.len())];
    // Walk backwards over the closest 4 tokens (skipping bare punctuation separators like `|` or `-`).
    let mut recent: Vec<&str> = Vec::with_capacity(4);
    for w in before.iter().rev() {
        let s = w.as_str();
        if matches!(s, "|" | "-" | "–" | "—" | ":" | "=" | "/") {
            continue;
        }
        recent.push(s);
        if recent.len() == 4 {
            break;
        }
    }
    if recent.is_empty() {
        return LabelKind::None;
    }
    let is_pos_single = |w: &str| matches!(w, "spn" | "mpn" | "p/n" | "pn" | "orderable" | "sap");
    let is_pos_pair = |prev: &str, curr: &str| {
        matches!(
            (prev, curr),
            ("part", "number" | "no" | "nr" | "num" | "#" | "id" | "code")
                | ("sales", "part" | "number" | "no")
                | (
                    "order" | "ordering",
                    "code" | "number" | "no" | "part" | "id"
                )
                | ("orderable", "part" | "device" | "code" | "number")
                | ("catalog" | "catalogue" | "cat", "number" | "no" | "code")
                | (
                    "type" | "model" | "product" | "article" | "item" | "material",
                    "number" | "no" | "code"
                )
                | ("commercial" | "device", "code" | "part" | "number")
        )
    };
    let is_neg_single = |w: &str| {
        matches!(
            w,
            "docid"
                | "revision"
                | "rev"
                | "table"
                | "figure"
                | "fig"
                | "section"
                | "page"
                | "chapter"
                | "appendix"
                | "errata"
        )
    };
    let is_neg_pair = |prev: &str, curr: &str| {
        matches!(
            (prev, curr),
            (
                "document"
                    | "doc"
                    | "literature"
                    | "publication"
                    | "datasheet"
                    | "reference"
                    | "ref"
                    | "drawing"
                    | "dwg"
                    | "report",
                "number" | "no" | "id" | "code" | "ref"
            ) | ("release", "date")
                | ("document", "revision" | "release")
        )
    };
    // Immediate preceding label (i == 0) decides non-MPN metadata so headers
    // like `Table 1: SN74HC595DR Ordering Information` or `Page 1 LM358DR` do
    // not falsely taint a real alphanumeric MPN that follows the table/page
    // number, while `Table 36`, `Page 44`, and `Document number: BST-...` are
    // caught precisely.
    if recent.len() >= 2 && is_neg_pair(recent[1], recent[0]) {
        return LabelKind::NonMpnMetadata;
    }
    if is_neg_single(recent[0]) {
        return LabelKind::NonMpnMetadata;
    }
    // Check positive identity at i == 0, and at i == 1 only across a single
    // non-numeric modifier word (e.g. `Part Number (Mfr): 0 273 141 185`),
    // never across a preceding digit/code token.
    let pos_limit = if recent.len() >= 2 && class(recent[0]) == 'w' {
        2
    } else {
        1
    };
    for i in 0..pos_limit {
        let curr = recent[i];
        if i + 1 < recent.len() && is_pos_pair(recent[i + 1], curr) {
            return LabelKind::PositiveIdentity;
        }
        if is_pos_single(curr) {
            return LabelKind::PositiveIdentity;
        }
    }
    LabelKind::None
}

/// Semantic role of one column in a detected ordering / packaging table header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColKind {
    Identity,
    Marking,
    Package,
    Pins,
    Other,
}

/// Column layout parsed from an ordering table's header block on a page.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OrderingSchema {
    cols: Vec<ColKind>,
    identity_col: usize,
}

fn col_of(schema: &OrderingSchema, kind: ColKind) -> Option<usize> {
    schema.cols.iter().position(|c| *c == kind)
}

/// Strip trailing parenthesized footnote markers `(1)`, `(1)(2)`, `(1,2)`
/// (including trailing unclosed `(1` / `(1)(2` after outer `)` trimming),
/// footnote superscript digits, dots, and line-wrap slashes from an alphabetic
/// header word (e.g. `"code(1)(2)"` -> `"code"`, `"number2"` -> `"number"`,
/// `"flash3"` -> `"flash"`, `"temp.5"` -> `"temp"`, `"finish/"` -> `"finish"`).
fn strip_trailing_header_footnotes(mut s: &str) -> &str {
    loop {
        let before = s;
        if let Some(open) = s.rfind('(') {
            let tail = &s[open + 1..];
            let inner = tail.strip_suffix(')').unwrap_or(tail);
            if !inner.is_empty()
                && inner.len() <= 8
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b',' | b'-' | b' '))
                && inner.bytes().any(|b| b.is_ascii_digit())
            {
                s = &s[..open];
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn header_word(w: &str) -> String {
    let without_fn = strip_trailing_header_footnotes(w);
    let trimmed = without_fn.trim_end_matches(|c: char| {
        c.is_ascii_digit() || c == '.' || c == '/' || is_trailing_footnote_mark(c)
    });
    if trimmed.len() >= 2
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '/')
    {
        trimmed.to_string()
    } else {
        w.to_string()
    }
}

/// Whether a line contains prose stop-words indicating body text rather than a
/// tabular column header.
fn is_prose_header_line(words: &[String]) -> bool {
    words.iter().any(|w| {
        matches!(
            w.as_str(),
            "the"
                | "this"
                | "that"
                | "however"
                | "please"
                | "contact"
                | "following"
                | "provides"
                | "uses"
                | "use"
                | "available"
                | "shall"
                | "should"
                | "must"
                | "can"
                | "will"
                | "is"
                | "are"
                | "was"
                | "were"
                | "have"
                | "has"
                | "for"
                | "with"
                | "from"
                | "due"
                | "because"
        )
    })
}

/// Consume column-header tokens left-to-right from `tokens`, appending typed
/// [`ColKind`] entries and returning how many header phrases matched.
/// Unrecognized non-punctuation header tokens before or between recognized
/// columns record a [`ColKind::Other`] slot so `identity_col` never shifts
/// left onto an earlier column (e.g. `PART  ORDERING CODE`).
fn scan_header_columns(tokens: &[String], out: &mut Vec<ColKind>) -> usize {
    let has_explicit_ordering_id = tokens.windows(2).any(|w| {
        matches!(
            (w[0].as_str(), w[1].as_str()),
            (
                "ordering" | "order",
                "code" | "number" | "no" | "part" | "id"
            ) | ("orderable", "part" | "device" | "code" | "number")
        )
    });
    let mut i = 0usize;
    let mut matched = 0usize;
    let mut pending_unrecognized = false;
    let mut last_unrecognized = "";
    let flush_unrecognized = |pending: &mut bool, out: &mut Vec<ColKind>| {
        if *pending {
            out.push(ColKind::Other);
            *pending = false;
        }
    };
    while i < tokens.len() {
        let t0 = tokens[i].as_str();
        if matches!(t0, "|" | "/" | "-" | "–" | "—" | "°c" | "c" | "mm") || is_pure_digits(t0)
        {
            i += 1;
            continue;
        }
        let t1 = tokens.get(i + 1).map(String::as_str).unwrap_or("");
        let t2 = tokens.get(i + 2).map(String::as_str).unwrap_or("");
        // 3-word column headers.
        if matches!(
            (t0, t1, t2),
            (
                "orderable" | "sales" | "ordering" | "manufacturer" | "device",
                "part",
                "number" | "no" | "code"
            ) | (
                "ordering" | "order" | "orderable",
                "product",
                "name" | "number" | "code"
            ) | (
                "atmel"
                    | "microchip"
                    | "ti"
                    | "st"
                    | "nxp"
                    | "maxim"
                    | "adi"
                    | "vishay"
                    | "diodes"
                    | "mcc",
                "ordering" | "order" | "part",
                "code" | "number" | "no"
            )
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Identity);
            matched += 1;
            i += 3;
            continue;
        }
        if matches!(
            (t0, t1, t2),
            ("top", "side", "marking" | "mark" | "marks")
                | (
                    "device" | "part" | "product" | "package" | "top",
                    "marking",
                    "code" | "id" | "text" | "symbol"
                )
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Marking);
            matched += 1;
            i += 3;
            continue;
        }
        // 2-word column headers.
        if matches!(
            (t0, t1),
            (
                "part" | "product" | "type" | "catalog" | "catalogue" | "cat" | "model",
                "number" | "no" | "nr" | "num" | "id" | "code" | "name"
            ) | (
                "order" | "ordering",
                "code" | "number" | "no" | "part" | "id"
            ) | ("orderable", "device" | "part" | "code" | "number")
                | ("device", "code" | "name" | "number" | "id")
                | ("commercial", "code" | "part")
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Identity);
            matched += 1;
            i += 2;
            continue;
        }
        if matches!(
            (t0, t1),
            (
                "part"
                    | "device"
                    | "package"
                    | "top"
                    | "top-side"
                    | "laser"
                    | "chip"
                    | "unit"
                    | "product"
                    | "type",
                "marking" | "mark" | "marks"
            ) | (
                "marking",
                "id" | "code" | "text" | "info" | "information" | "symbol"
            ) | ("mark", "code" | "id")
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Marking);
            matched += 1;
            i += 2;
            continue;
        }
        if matches!((t0, t1), ("pin" | "lead", "count")) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Pins);
            matched += 1;
            i += 2;
            continue;
        }
        if matches!(
            (t0, t1),
            (
                "package"
                    | "base"
                    | "reel"
                    | "order"
                    | "packing"
                    | "min"
                    | "standard"
                    | "std"
                    | "spq",
                "qty" | "quantity"
            ) | ("delivery", "mode" | "type")
                | ("material", "type")
                | ("lead", "finish" | "free")
                | ("ball", "material")
                | ("msl", "rating" | "level")
                | ("peak", "reflow")
                | (
                    "op" | "operating" | "ambient" | "junction" | "temp" | "temperature",
                    "temp" | "temperature" | "range"
                )
                | (
                    "packing" | "packaging",
                    "type" | "mode" | "method" | "qty" | "quantity"
                )
                | ("output" | "supply", "voltage")
                | ("eco", "plan")
                | ("circuit", "configuration")
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Other);
            matched += 1;
            i += 2;
            continue;
        }
        if matches!(
            (t0, t1),
            (
                "package",
                "type" | "code" | "name" | "style" | "outline" | "case" | "drawing" | "designator"
            ) | ("case", "type" | "code" | "style" | "outline")
        ) {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Package);
            matched += 1;
            i += 2;
            continue;
        }
        // 1-word column headers.
        if matches!(t0, "mpn" | "spn" | "p/n" | "pn" | "orderable") {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Identity);
            matched += 1;
            i += 1;
            continue;
        }
        if matches!(t0, "marking" | "markings") {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Marking);
            matched += 1;
            i += 1;
            continue;
        }
        if matches!(t0, "package" | "footprint" | "outline") {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Package);
            matched += 1;
            i += 1;
            continue;
        }
        if t0 == "pins" {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Pins);
            matched += 1;
            i += 1;
            continue;
        }
        if (t0 == "part" && has_explicit_ordering_id)
            || matches!(
                t0,
                "density"
                    | "weight"
                    | "qty"
                    | "quantity"
                    | "packing"
                    | "packaging"
                    | "carrier"
                    | "delivery"
                    | "status"
                    | "rohs"
                    | "msl"
                    | "flash"
                    | "psram"
                    | "sram"
                    | "memory"
                    | "condition"
                    | "range"
                    | "size"
                    | "voltage"
                    | "current"
                    | "frequency"
                    | "grade"
                    | "temp"
                    | "temperature"
                    | "description"
                    | "comments"
                    | "notes"
                    | "configuration"
                    | "remarks"
                    | "remark"
                    | "field"
                    | "application"
                    | "applications"
            )
        {
            flush_unrecognized(&mut pending_unrecognized, out);
            out.push(ColKind::Other);
            matched += 1;
            i += 1;
            continue;
        }
        // Record unrecognized non-punctuation header tokens before/between
        // recognized columns as a `ColKind::Other` slot (never silently
        // discarding them and shifting `identity_col` left to 0).
        if t0.chars().any(char::is_alphanumeric) {
            pending_unrecognized = true;
            last_unrecognized = t0;
        }
        i += 1;
    }
    if pending_unrecognized && !matches!(last_unrecognized, "note" | "notes") {
        flush_unrecognized(&mut pending_unrecognized, out);
    }
    matched
}

/// Whether `raw` is a `KEY: VALUE` field/prose line (e.g.
/// `MARKING: FULL PART NUMBER`), where a colon `:` appears with non-empty
/// words on both sides.
fn is_key_value_field_line(raw: &str) -> bool {
    let Some(pos) = raw.find(':') else {
        return false;
    };
    let lhs = raw[..pos].trim();
    let rhs = raw[pos + 1..].trim();
    !lhs.is_empty() && !rhs.is_empty()
}

/// Try to parse a single header line (or multi-line wrapped header block
/// starting at `lines[start]`) into an [`OrderingSchema`] plus the index of
/// the last line consumed by the header.
fn parse_ordering_header_at(lines: &[PageLine], start: usize) -> Option<(OrderingSchema, usize)> {
    let first = &lines[start];
    if first.words.len() < 2
        || first.words.len() > 36
        || is_prose_header_line(&first.words)
        || is_key_value_field_line(&first.raw)
    {
        return None;
    }
    // Data rows starting with status keywords or numeric measurements are never headers.
    if first
        .words
        .iter()
        .any(|w| matches!(w.as_str(), "active" | "obsolete" | "nrnd"))
    {
        return None;
    }
    let norm0: Vec<String> = first.words.iter().map(|w| header_word(w)).collect();
    // Reject prose/field modifier words like `MARKING FULL PART NUMBER`.
    if norm0.iter().any(|w| w == "full") {
        return None;
    }
    let mut cols = Vec::new();
    let m0 = scan_header_columns(&norm0, &mut cols);
    if m0 < 2 {
        return None;
    }
    let id_count0 = cols.iter().filter(|c| **c == ColKind::Identity).count();
    if id_count0 != 1 {
        return None;
    }
    let mut end = start;
    // Absorb consecutive wrapped header continuation lines (e.g. TI's
    // multi-line header `Orderable part number Status` -> `(1)` ->
    // `Material type` -> `Lead finish/` -> `Ball material` -> `MSL rating/`
    // -> `Peak reflow` -> `Op temp (°C) Part marking` -> `(6)`).
    if cols.first() == Some(&ColKind::Identity) {
        let mut idx = start + 1;
        while idx < lines.len() && idx <= start + 24 {
            let line = &lines[idx];
            if line.words.is_empty()
                || line.words.len() > 24
                || is_prose_header_line(&line.words)
                || is_key_value_field_line(&line.raw)
                || line
                    .words
                    .iter()
                    .any(|w| matches!(w.as_str(), "active" | "obsolete" | "nrnd"))
            {
                break;
            }
            // Footnote marker line like `(1)` or `(6)` inside a wrapped header.
            if line.words.len() == 1 && is_pure_digits(&line.words[0]) {
                end = idx;
                idx += 1;
                continue;
            }
            let norm: Vec<String> = line.words.iter().map(|w| header_word(w)).collect();
            // Skip wrapped compliance / sub-column label rows (e.g. Diodes Inc
            // `Lead Free | Green | Lead Free | Green` or `RoHS Compliant | RoHS Compliant and Green`)
            // without extending `cols`.
            let is_compliance_sub_header =
                norm.iter().any(|w| w.chars().any(char::is_alphanumeric))
                    && norm.iter().all(|w| {
                        matches!(
                            w.as_str(),
                            "|" | "/"
                                | "-"
                                | "–"
                                | "&"
                                | "lead"
                                | "free"
                                | "green"
                                | "rohs"
                                | "compliant"
                                | "pb-free"
                                | "halogen"
                                | "and"
                                | "non-green"
                                | "standard"
                        )
                    });
            if is_compliance_sub_header {
                end = idx;
                idx += 1;
                continue;
            }
            let mut extra = Vec::new();
            let m = scan_header_columns(&norm, &mut extra);
            if m == 0 || extra.contains(&ColKind::Identity) {
                break;
            }
            cols.extend(extra);
            end = idx;
            idx += 1;
        }
    }
    let identity_col = cols.iter().position(|c| *c == ColKind::Identity)?;
    if cols.len() < 2 {
        return None;
    }
    Some((OrderingSchema { cols, identity_col }, end))
}

/// Whether a line terminates an active ordering table (footnote prose, major
/// non-ordering section heading, or "Continued" trailer). Never terminates on
/// a data row containing `|` separators, status keywords
/// (`Active`/`Obsolete`/`NRND`/`Production`), or a leading alphanumeric part
/// code (e.g. TI's `N/A for Pkg Type` rows).
fn ends_ordering_table(line: &PageLine) -> bool {
    if line.words.is_empty() {
        return false;
    }
    if line.words[0] == "continued" {
        return true;
    }
    if matches!(line.words[0].as_str(), "note" | "notes") && !line.words.iter().any(|w| w == "|") {
        return true;
    }
    if class(&line.words[0]) == 'c'
        || line.words.iter().any(|w| {
            matches!(
                w.as_str(),
                "|" | "active" | "obsolete" | "nrnd" | "production"
            )
        })
    {
        return false;
    }
    // Major non-ordering section headings immediately end any active ordering table.
    let is_section_heading = line.words.windows(2).any(|w| {
        matches!(
            (w[0].as_str(), w[1].as_str()),
            ("maximum", "ratings" | "rating")
                | ("absolute", "maximum")
                | (
                    "electrical",
                    "characteristics" | "specifications" | "parameters" | "data"
                )
                | (
                    "thermal",
                    "characteristics"
                        | "resistance"
                        | "data"
                        | "information"
                        | "ratings"
                        | "properties"
                )
                | (
                    "mechanical",
                    "data"
                        | "outline"
                        | "dimensions"
                        | "drawings"
                        | "drawing"
                        | "specifications"
                        | "information"
                )
                | (
                    "pin",
                    "configuration"
                        | "configurations"
                        | "assignment"
                        | "assignments"
                        | "description"
                        | "descriptions"
                        | "functions"
                        | "out"
                )
                | ("functional", "description" | "diagram" | "overview")
                | ("typical", "characteristics" | "performance" | "application")
                | ("package", "dimensions" | "mechanical")
        )
    }) || (line.words.len() <= 4
        && line
            .words
            .iter()
            .any(|w| matches!(w.as_str(), "thermal" | "mechanical"))
        && !line.words.iter().any(|w| class(w) == 'c'));
    if is_section_heading {
        return true;
    }
    // Genuine prose sentence or footnote (e.g. "1. The marking code can be rotated...").
    let prose_words = line.words.iter().filter(|w| class(w) == 'w').count();
    let has_sentence_word = line.words.iter().any(|w| {
        matches!(
            w.as_str(),
            "the"
                | "this"
                | "that"
                | "however"
                | "please"
                | "following"
                | "provides"
                | "uses"
                | "can"
                | "shall"
                | "should"
                | "must"
                | "are"
                | "is"
                | "was"
                | "were"
        )
    });
    prose_words >= 7 && prose_words * 5 >= line.words.len() * 4 && has_sentence_word
}

/// One logical column chunk on a table data row: half-open token range in `line.words`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowChunk {
    start: usize,
    end: usize,
}

fn is_measurement_unit(w: &str) -> bool {
    matches!(
        w,
        "mg" | "g"
            | "kg"
            | "mm"
            | "mil"
            | "mb"
            | "kb"
            | "gb"
            | "mbit"
            | "kbit"
            | "v"
            | "mv"
            | "ma"
            | "a"
            | "mhz"
            | "khz"
            | "hz"
            | "°c"
            | "c"
            | "hr"
    )
}

fn is_packing_token(w: &str) -> bool {
    w.contains("tape")
        || w.contains("reel")
        || w.contains("t&r")
        || matches!(
            w,
            "tube" | "tray" | "bulk" | "large" | "small" | "cut" | "mini"
        )
}

/// Whether `s` (already lowercased) is a numeric value with a trailing
/// physical/electrical unit (e.g. `28v`, `65.2a`, `10ma`, `100mhz`, `3.3v`).
fn is_numeric_with_unit(s: &str) -> bool {
    let trimmed = s.trim_start_matches(['+', '-']);
    let num_end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    if num_end == 0 || num_end == trimmed.len() {
        return false;
    }
    let unit = &trimmed[num_end..];
    unit.chars().all(|c| c.is_ascii_alphabetic() || c == '°')
        && (is_measurement_unit(unit)
            || matches!(
                unit,
                "kv" | "ua"
                    | "na"
                    | "w"
                    | "mw"
                    | "kw"
                    | "ghz"
                    | "ms"
                    | "us"
                    | "ns"
                    | "ps"
                    | "s"
                    | "pf"
                    | "nf"
                    | "uf"
                    | "f"
                    | "nh"
                    | "uh"
                    | "h"
                    | "ohm"
                    | "kohm"
                    | "mohm"
                    | "db"
                    | "k"
                    | "pcs"
                    | "pct"
            ))
}

/// Whether `s` (already lowercased, hyphen-normalized) is a temperature,
/// voltage, or unit/range expression (e.g. `4.5-5.5v`, `2.7v-5.5v`,
/// `-40°c`, `100mhz`) rather than an orderable part number.
fn is_temp_voltage_or_unit_range(s: &str) -> bool {
    if is_numeric_with_unit(s)
        || s.contains('°')
        || s.contains('~')
        || s.starts_with('-')
        || s.starts_with('+')
    {
        return true;
    }
    if s.contains('-') {
        let parts: Vec<&str> = s.split('-').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2
            && parts.iter().all(|p| {
                p.chars().all(|c| c.is_ascii_digit() || c == '.')
                    && p.bytes().any(|b| b.is_ascii_digit())
                    || is_numeric_with_unit(p)
            })
        {
            return true;
        }
    }
    false
}

/// Segment a table data row into logical column chunks so multi-word cells
/// (`Tape and reel`, `3000/7‖/Tape & Reel`, `16.7 mg`, `16 MB (Quad SPI)`,
/// `-40 to 85`, `USBLC6-2SC6 (1)`, `0 273 141 185`) map cleanly to table
/// columns.
fn row_chunks(line: &PageLine) -> Vec<RowChunk> {
    let words = &line.words;
    let mut chunks: Vec<RowChunk> = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        let w = words[i].as_str();
        if w == "|" {
            i += 1;
            continue;
        }
        // Attach parenthetical qualifiers (`(1)`, `(Quad SPI)`, `(D)`, `(KTT)`)
        // to the preceding chunk unless the line starts with one.
        if line.paren_tokens.get(i).copied().unwrap_or(false) && !chunks.is_empty() {
            let mut end = i + 1;
            while end < words.len() && line.paren_tokens.get(end).copied().unwrap_or(false) {
                end += 1;
            }
            if let Some(last) = chunks.last_mut() {
                last.end = end;
            }
            i = end;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        // 1. Space-grouped pure-digit identifier inside the same layout cell.
        if is_pure_digits(w) {
            let cell_id = line.word_cell.get(start).copied().unwrap_or(usize::MAX);
            while end < words.len()
                && is_pure_digits(&words[end])
                && line.word_cell.get(end).copied() == Some(cell_id)
            {
                end += 1;
            }
        }
        // 2. Temperature range (`-40 to 85`, `–40 ~ 65`, `0 to 70`).
        if end < words.len()
            && matches!(words[end].as_str(), "to" | "~" | "-" | "–")
            && words.get(end + 1).is_some_and(|n| has_digit(n))
        {
            end += 2;
            if words.get(end).is_some_and(|u| is_measurement_unit(u)) {
                end += 1;
            }
        }
        // 3. Number + unit (`16.7 mg`, `16 MB`, `8 MB`, `208 mil`).
        else if has_digit(w)
            && !has_letter(w)
            && words.get(end).is_some_and(|u| is_measurement_unit(u))
        {
            end += 1;
        }
        // 4. Packing / delivery phrase (`Tape and reel`, `3000/7‖/Tape & Reel`, `LARGE T&R`).
        else if is_packing_token(w) {
            while end < words.len()
                && (matches!(words[end].as_str(), "&" | "and") || is_packing_token(&words[end]))
            {
                end += 1;
            }
        }
        // 5. Order-code alternatives joined by `"or"` (e.g. `BAT41-TR or BAT41-TAP`),
        //    or a space-separated short suffix in the same multi-cell column
        //    (e.g. `LIS2DW12 TR` when columns are separated by 2+ spaces/tabs).
        else if has_digit(w) {
            while end + 1 < words.len() && words[end] == "or" && has_digit(&words[end + 1]) {
                end += 2;
            }
            if end == start + 1
                && line.cells.len() >= 2
                && end < words.len()
                && line.word_cell.get(start) == line.word_cell.get(end)
                && (1..=3).contains(&words[end].len())
                && words[end].bytes().all(|b| b.is_ascii_alphabetic())
                && !is_packing_token(&words[end])
                && !is_measurement_unit(&words[end])
                && package_family(&words[end]).is_none()
            {
                end += 1;
            }
        }
        chunks.push(RowChunk { start, end });
        i = end;
    }
    chunks
}

/// Canonical package family tag extracted from a package code, preset name, or
/// ordering-table row (e.g. `"SOIC-16"` / `"SOIC (D)"` -> `"soic"`,
/// `"SSOP (DB)"` -> `"ssop"`, `"TSSOP-16"` -> `"tssop"`, `"PDIP-8"` -> `"dip"`,
/// `"SOT23-6L"` / `"SOT-23-6"` / `"SOT25"` -> `"sot23"`, `"WSON-8"` -> `"son"`).
/// Normalize Unicode hyphen/dash variants (`U+2010`..`U+2013`, `U+2212`) to
/// canonical ASCII `-` so order codes printed with non-breaking hyphens or
/// minus signs match ASCII queries and are always persisted as ASCII.
pub(crate) fn normalize_hyphens(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    s.chars()
        .map(|c| match c {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2212}' => '-',
            other => other,
        })
        .collect()
}

/// Whether `s` is a memory density / capacity value (e.g. `32M-bit`, `64M-bit`,
/// `128Mbit`, `4Mb`, `512KB`, `16MB`, `2G-bit`) that must never be classified
/// as an orderable part number.
fn is_density_token(s: &str) -> bool {
    let norm = normalize_hyphens(s.trim()).to_ascii_lowercase();
    let bytes = norm.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    if i == 0 || !bytes[..i].iter().any(u8::is_ascii_digit) {
        return false;
    }
    let rest = &norm[i..];
    matches!(
        rest,
        "k-bit"
            | "m-bit"
            | "g-bit"
            | "kbit"
            | "mbit"
            | "gbit"
            | "k-bits"
            | "m-bits"
            | "g-bits"
            | "kbits"
            | "mbits"
            | "gbits"
            | "kb"
            | "mb"
            | "gb"
            | "kbyte"
            | "mbyte"
            | "gbyte"
            | "kbytes"
            | "mbytes"
            | "gbytes"
            | "bit"
            | "bits"
    )
}

/// Whether `candidate` is a sibling orderable part number in an adjacent
/// sub-column of `first` (e.g. `AP3012KTR-E1` and `AP3012KTR-G1` under split
/// RoHS / Green sub-columns of `Part Number`), rather than a chip marking.
fn is_sibling_order_code(first: &str, candidate: &str) -> bool {
    let a = normalize_hyphens(first.trim()).to_ascii_uppercase();
    let b = normalize_hyphens(candidate.trim()).to_ascii_uppercase();
    if a.is_empty()
        || b.is_empty()
        || a == b
        || a.contains(char::is_whitespace)
        || b.contains(char::is_whitespace)
        || a.len() < 6
        || b.len() < 6
        || a.len().abs_diff(b.len()) > 2
        || !has_digit(&a)
        || !has_letter(&a)
        || !has_digit(&b)
        || !has_letter(&b)
        || is_density_token(&a)
        || is_density_token(&b)
    {
        return false;
    }
    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    if common < 5 {
        return false;
    }
    // Same hyphenated stem (e.g. `AP3012KTR-` for `AP3012KTR-E1` / `-G1`), or
    // >= 60% shared leading characters of matching alphanumeric order codes.
    let shared_hyphen_stem = a.rfind('-').is_some_and(|pos| pos >= 4 && common > pos);
    shared_hyphen_stem || common * 5 >= a.len().max(b.len()) * 3
}

/// Strip a settled manufacturer prefix from an order code at a word boundary
/// (case-insensitive), e.g. `"MEMSIC MMC5603NJ"` + `"MEMSIC"` -> `"MMC5603NJ"`.
fn strip_manufacturer_prefix(mpn: &str, manufacturer: &str) -> String {
    let mpn_trim = normalize_hyphens(mpn.trim());
    let maker_trim = manufacturer.trim();
    if mpn_trim.is_empty() || maker_trim.is_empty() {
        return mpn_trim;
    }
    let mpn_words: Vec<&str> = mpn_trim.split_whitespace().collect();
    let maker_words: Vec<&str> = maker_trim.split_whitespace().collect();
    if mpn_words.len() <= maker_words.len() {
        return mpn_trim;
    }
    let matches_prefix = mpn_words
        .iter()
        .zip(maker_words.iter())
        .all(|(a, b)| word(a) == word(b));
    if !matches_prefix {
        return mpn_trim;
    }
    let remainder = mpn_words[maker_words.len()..].join(" ");
    if !remainder.is_empty() && has_digit(&remainder) {
        remainder
    } else {
        mpn_trim
    }
}

pub(crate) fn package_family(text: &str) -> Option<&'static str> {
    let low = text.to_lowercase();
    for token in low.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        let t = token.trim_matches('-');
        if t.is_empty() {
            continue;
        }
        if t.starts_with("tssop") {
            return Some("tssop");
        }
        if t.starts_with("vssop") {
            return Some("vssop");
        }
        if t.starts_with("msop") {
            return Some("msop");
        }
        if t.starts_with("qsop") {
            return Some("qsop");
        }
        if t.starts_with("ssop") {
            return Some("ssop");
        }
        if t.starts_with("soic")
            || matches!(t, "so-8" | "so-14" | "so-16" | "sop")
            || t.starts_with("sop-")
        {
            return Some("soic");
        }
        if t.starts_with("sot-666") || t == "sot666" {
            return Some("sot666");
        }
        if t.starts_with("sot-223") || t == "sot223" {
            return Some("sot223");
        }
        if t.starts_with("sot-89") || t.starts_with("sot89") {
            return Some("sot89");
        }
        if t.starts_with("sc70")
            || t.starts_with("sc-70")
            || t.starts_with("sot-353")
            || t.starts_with("sot-363")
            || matches!(t, "sot353" | "sot363")
        {
            return Some("sc70");
        }
        if t.starts_with("sot-23")
            || t.starts_with("sot23")
            || t.starts_with("tsot-23")
            || t.starts_with("tsot23")
            || matches!(t, "sot25" | "sot26")
        {
            return Some("sot23");
        }
        if t.starts_with("sod-123") || t == "sod123" {
            return Some("sod123");
        }
        if t.starts_with("do-214") || t.starts_with("do214") {
            return Some("do214");
        }
        if t.starts_with("pdip") || t.starts_with("cdip") || t == "dip" || t.starts_with("dip-") {
            return Some("dip");
        }
        if t.starts_with("wson")
            || t.starts_with("uson")
            || t.starts_with("vson")
            || t.starts_with("son-")
        {
            return Some("son");
        }
        if t.starts_with("qfn")
            || t.starts_with("vqfn")
            || t.starts_with("wqfn")
            || t.starts_with("uqfn")
            || t.starts_with("ufqfpn")
            || t.starts_with("vfqfpn")
            || t.starts_with("qfpn")
            || t.starts_with("dfn")
        {
            return Some("qfn");
        }
        if t.starts_with("tqfp") || t.starts_with("lqfp") || t.starts_with("qfp") {
            return Some("qfp");
        }
        if t.starts_with("tfbga")
            || t.starts_with("fbga")
            || t.starts_with("vfbga")
            || t.starts_with("bga")
        {
            return Some("bga");
        }
        if t.starts_with("wlcsp") || t.starts_with("csp") {
            return Some("csp");
        }
        if t.starts_with("lga") {
            return Some("lga");
        }
        if t.starts_with("plcc") {
            return Some("plcc");
        }
        if t.starts_with("lccc") {
            return Some("lccc");
        }
        if t == "cfp" {
            return Some("cfp");
        }
        if t.starts_with("ddpak") || t.starts_with("to-263") || t.starts_with("to263") {
            return Some("to263");
        }
        if t.starts_with("dpak") || t.starts_with("to-252") || t.starts_with("to252") {
            return Some("to252");
        }
        if t.starts_with("to-220") || t.starts_with("to220") {
            return Some("to220");
        }
    }
    None
}

fn drafted_package_family(state: &State) -> Option<&'static str> {
    package_family(&state.code).or_else(|| package_family(&state.preset))
}

/// Parse a pin-count suffix segment such as `"16"`, `"6l"`, `"8ep"`, `"5"`.
fn parse_pin_segment(segment: &str) -> Option<u32> {
    let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &segment[digits.len()..];
    if !rest.is_empty() && !matches!(rest, "l" | "p" | "n" | "ep") {
        return None;
    }
    let n = digits.parse::<u32>().ok()?;
    (2..=512).contains(&n).then_some(n)
}

/// Extract an explicit pin count from a package code token while distinguishing
/// JEDEC numeric outline family numbers (`TO-220`, `TO-263`, `TO-252`,
/// `SOT-23`, `SOT-223`, `SOT-89`, `SC-70`, `SOD-123`, `DO-214`) from actual
/// pin counts (`SOT-23-5` -> 5, `TO-220-3` -> 3, `SOIC-16` -> 16,
/// `SOT23-6L` -> 6, `SOT25` -> 5, `SOT353` -> 5).
pub(crate) fn package_token_pins(token: &str) -> Option<u32> {
    let low = token.trim_matches('-').to_lowercase();
    match low.as_str() {
        "sot25" | "sot353" => return Some(5),
        "sot26" | "sot363" => return Some(6),
        _ => {}
    }
    let parts: Vec<&str> = low.split('-').collect();
    if parts.len() < 2 {
        return None;
    }
    if matches!(parts[0], "to" | "sot" | "tsot" | "sc" | "sod" | "do") {
        // 2-segment JEDEC numeric outline (`TO-220`, `SOT-23`, `SC-70`, `SOD-123`, `DO-214`)
        // encodes the outline family number, NOT a pin count. Only a 3rd segment
        // (`SOT-23-5`, `SC-70-6`, `TO-263-5`, `TO-220-3`) encodes a pin count.
        let pin_seg = parts.get(2)?;
        return parse_pin_segment(pin_seg);
    }
    parse_pin_segment(parts[1])
}

/// Parse a standalone pure-digit pin-count chunk (`"3"`, `"5"`, `"16"`).
fn chunk_pin_count(line: &PageLine, chunk: RowChunk) -> Option<u32> {
    if chunk.end != chunk.start + 1 {
        return None;
    }
    let tok = line.words.get(chunk.start)?;
    if !is_pure_digits(tok) {
        return None;
    }
    let n = tok.parse::<u32>().ok()?;
    (2..=512).contains(&n).then_some(n)
}

fn extract_row_pins(
    line: &PageLine,
    chunks: &[RowChunk],
    pkg_chunk: RowChunk,
    pkg_chunk_idx: usize,
    schema: Option<&OrderingSchema>,
) -> Option<u32> {
    // 1. Prioritize an explicit TI-style `Package (Code) | Pins` cell right
    //    after the package chunk (e.g. `TO-220 (NDE) | 3`, `SOT-23 (DBV) | 5`).
    if line.words.get(pkg_chunk.end).map(String::as_str) == Some("|")
        && let Some(next) = line.words.get(pkg_chunk.end + 1)
        && is_pure_digits(next)
        && let Ok(n) = next.parse::<u32>()
        && (2..=512).contains(&n)
    {
        return Some(n);
    }
    // 2. Prioritize an explicit `Pins` / `Pin Count` / `Lead Count` column in
    //    the table schema before falling back to package-token parsing.
    if let Some(s) = schema
        && let Some(pins_col) = col_of(s, ColKind::Pins)
    {
        if chunks.len() == s.cols.len()
            && let Some(&ch) = chunks.get(pins_col)
            && let Some(n) = chunk_pin_count(line, ch)
        {
            return Some(n);
        }
        if pins_col > 0
            && s.cols.get(pins_col - 1) == Some(&ColKind::Package)
            && let Some(&ch) = chunks.get(pkg_chunk_idx + 1)
            && let Some(n) = chunk_pin_count(line, ch)
        {
            return Some(n);
        }
    }
    // 3. Fall back to pin count encoded directly inside the package token.
    if let Some(ws) = line.words.get(pkg_chunk.start..pkg_chunk.end) {
        for w in ws {
            if package_family(w).is_some()
                && let Some(n) = package_token_pins(w)
            {
                return Some(n);
            }
        }
    }
    None
}

/// Extract the row's package family and explicit pin count from non-skipped
/// chunks of an ordering-table data row, falling back to `line.carried_package`
/// when the package cell was merged across rows or wrapped onto a preceding line
/// (e.g. Diodes `SO-8 -40 to +85°C` banner rows or Winbond `TFBGA-24 8x6-mm`).
fn extract_row_package_info(
    line: &PageLine,
    chunks: &[RowChunk],
    schema: Option<&OrderingSchema>,
    skip_a: usize,
    skip_b: Option<usize>,
) -> (Option<&'static str>, Option<u32>) {
    for (idx, ch) in chunks.iter().enumerate() {
        if idx == skip_a || skip_b == Some(idx) {
            continue;
        }
        if let Some(ws) = line.words.get(ch.start..ch.end)
            && let Some(fam) = ws.iter().find_map(|w| package_family(w))
        {
            return (Some(fam), extract_row_pins(line, chunks, *ch, idx, schema));
        }
    }
    line.carried_package
}

/// Inspect `line` under an active `schema` to distinguish a package banner /
/// wrapped package line (`SOT25 -40 to +85°C`, `SO-8 -40 to +85°C`,
/// `TFBGA-24 8x6-mm`) from a complete orderable data row that carries its own
/// inline package. Returns:
/// - `Some((Some(fam), pins))` when `line` is a package banner/wrapped line
///   whose package should carry down to subsequent rows;
/// - `Some((None, None))` when `line` is a complete data row with its own
///   inline package (clearing any prior carried banner so it never bleeds);
/// - `None` when `line` has no package declaration (leaving carried state as-is).
fn line_carried_package_update(
    line: &PageLine,
    schema: &OrderingSchema,
) -> Option<(Option<&'static str>, Option<u32>)> {
    let chunks = row_chunks(line);
    let mut found_pkg = None;
    for (idx, ch) in chunks.iter().enumerate() {
        if let Some(ws) = line.words.get(ch.start..ch.end)
            && let Some(fam) = ws.iter().find_map(|w| package_family(w))
        {
            found_pkg = Some((fam, extract_row_pins(line, &chunks, *ch, idx, Some(schema))));
            break;
        }
    }
    let (fam, pins) = found_pkg?;
    let cols_after = schema.cols.len().saturating_sub(schema.identity_col + 1);
    let is_complete_data_row = if schema.identity_col == 0 {
        chunks.len() >= 2
            && line
                .words
                .first()
                .is_some_and(|w| package_family(w).is_none() && has_digit(w))
    } else if cols_after == 0 {
        chunks.len() >= 2
            && chunks
                .last()
                .and_then(|c| line.words.get(c.start))
                .is_some_and(|w| package_family(w).is_none() && has_digit(w))
    } else {
        chunks.len() > cols_after + 1
    };
    if is_complete_data_row {
        Some((None, None))
    } else {
        Some((Some(fam), pins))
    }
}

/// Exposed-pad / thermal-tab terminal count for `state`, inspecting:
/// (a) committed pin rows (`state.ep_terminals` and active `state.chunk_rows`),
/// (b) non-zero `ep_width`/`ep_length` (or no-lead `pad_width`/`pad_length`) in
///     `state.read_params` / `state.preset_lengths`,
/// (c) package family/form fallback (`sot223`/`sot89`/`to252`/`to263`/`to220`,
///     or odd-terminal `qfn`/`dfn`/`son`/`quad-no-lead`/`dual-no-lead`).
fn ep_terminal_count(state: &State) -> u32 {
    let chunk_ep = state
        .chunk_rows
        .iter()
        .filter(|r| crate::is_ep_pin_row(r))
        .count() as u32;
    let pin_ep = state.ep_terminals.max(chunk_ep);
    if pin_ep > 0 {
        return pin_ep;
    }
    let has_pos_param = |key: &str| {
        matches!(
            state.read_params.get(key),
            Some(crate::lengths::Param::Whole(v)) if *v > 0
        ) || state.preset_lengths.get(key).is_some_and(|&v| v > 0)
    };
    if has_pos_param("ep_width") || has_pos_param("ep_length") {
        return 1;
    }
    let fam = drafted_package_family(state);
    let form = state.form.to_ascii_lowercase();
    let is_no_lead = matches!(fam, Some("qfn" | "son" | "lga"))
        || state.generator == "no-lead"
        || form.contains("no-lead")
        || form.contains("qfn")
        || form.contains("dfn")
        || form.contains("son");
    if is_no_lead && (has_pos_param("pad_width") || has_pos_param("pad_length")) {
        return 1;
    }
    if matches!(fam, Some("sot223" | "sot89" | "to252" | "to263" | "to220"))
        || matches!(
            form.as_str(),
            "sot223"
                | "sot-223"
                | "sot89"
                | "sot-89"
                | "to252"
                | "to-252"
                | "to263"
                | "to-263"
                | "to220"
                | "to-220"
        )
    {
        return 1;
    }
    if is_no_lead && state.terminals > 1 && state.terminals % 2 == 1 {
        return 1;
    }
    0
}

/// Whether a datasheet's lead count `row_pins` is compatible with the drafted
/// terminal count `state.terminals` (exact match, or `row_pins + ep == terminals`
/// when the package includes exposed pad(s) / tab(s)).
fn pin_count_compatible(state: &State, row_pins: u32) -> bool {
    if state.terminals == 0 || row_pins == state.terminals {
        return true;
    }
    let ep = ep_terminal_count(state);
    ep > 0 && state.terminals > ep && row_pins + ep == state.terminals
}

/// Format a structured package/pin-count conflict description when an ordering
/// table row conflicts with the already-drafted package (`state.code`/`state.preset`
/// and `state.terminals`). Returns `None` when compatible or indeterminate.
fn package_conflict_detail(
    state: &State,
    drafted_pkg: Option<&'static str>,
    row_pkg: Option<&'static str>,
    row_pins: Option<u32>,
) -> Option<String> {
    let drafted_pins = (state.terminals > 0).then_some(state.terminals);
    let pkg_bad = drafted_pkg.is_some_and(|want| row_pkg.is_some_and(|got| got != want));
    let pins_bad = row_pins.is_some_and(|got| !pin_count_compatible(state, got));
    if !pkg_bad && !pins_bad {
        return None;
    }
    let row_desc = match (row_pkg, row_pins) {
        (Some(p), Some(n)) => format!("{p}-{n}"),
        (Some(p), None) => p.to_string(),
        (None, Some(n)) => format!("{n}-pin"),
        (None, None) => "unknown".into(),
    };
    let want_desc = match (drafted_pkg, drafted_pins) {
        (Some(p), Some(n)) => format!("{p}-{n}"),
        (Some(p), None) => p.to_string(),
        (None, Some(n)) => format!("{n}-pin"),
        (None, None) => "drafted package".into(),
    };
    Some(format!("row {row_desc} conflicts with drafted {want_desc}"))
}

/// One orderable candidate resolved from a row whose `Marking` column matched
/// the user's input, together with the row's package family, pin count, and
/// lifecycle flag.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MarkingResolution {
    orderable: String,
    marking: String,
    row_package: Option<&'static str>,
    row_pins: Option<u32>,
    obsolete: bool,
}

/// Classification of a match span `(abs_start..abs_end)` inside a data row
/// governed by an [`OrderingSchema`].
enum RowColumnMatch {
    /// Match sits in the ordering table's `Identity` (`Order code` / `Part Number`
    /// / `Product Number`) column; carries the row's package family and pin count.
    Identity {
        row_package: Option<&'static str>,
        row_pins: Option<u32>,
    },
    /// Match sits in the `Marking` column; carries the row's original-case
    /// orderable part number, row package family, pin count, and obsolete/NRND flag.
    Marking {
        orderable: Option<String>,
        row_package: Option<&'static str>,
        row_pins: Option<u32>,
        obsolete: bool,
    },
    /// Match sits in another non-identity column (`Package`, `Base qty`, `Flash`,
    /// `Density`, `MSL`, etc.).
    OtherNonIdentity,
}

/// Extract the clean original-case orderable part number from `chunk` on `line`
/// (stripping parenthetical footnote markers like `(1)` from `USBLC6-2SC6 (1)`).
fn chunk_identity_value(line: &PageLine, chunk: RowChunk) -> Option<String> {
    let parts: Vec<&str> = (chunk.start..chunk.end)
        .filter(|&k| !line.paren_tokens.get(k).copied().unwrap_or(false))
        .filter_map(|k| line.orig_words.get(k).map(String::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" ");
    (has_digit(&joined) && !is_density_token(&joined)).then_some(joined)
}

/// Whether `span_text` has the shape of a standalone orderable part number
/// (e.g. `ATmega8-16AU`, `ATmega32U4-AU`, `ATmega32U2-AU`, `TIP31C`),
/// rejecting short AVR package codes (`32A`, `28P3`, `44ML`, `44PW`, `32M1-A`,
/// `14S1`), densities, packing tokens, and temperature/voltage/unit ranges.
fn is_standalone_order_code(span_text: &str) -> bool {
    let trimmed = normalize_hyphens(span_text.trim());
    let low = trimmed.to_ascii_lowercase();
    let starts_letter = trimmed
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic);
    let before_dash_letters = trimmed
        .split('-')
        .next()
        .unwrap_or("")
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .count();
    let total_letters = trimmed.bytes().filter(u8::is_ascii_alphabetic).count();
    let code_shape = starts_letter
        || (trimmed.contains('-') && (before_dash_letters >= 2 || total_letters >= 3));
    trimmed.len() >= 6
        && !trimmed.contains(char::is_whitespace)
        && has_letter(&trimmed)
        && has_digit(&trimmed)
        && code_shape
        && !is_density_token(&trimmed)
        && package_family(&trimmed).is_none()
        && !is_packing_token(&low)
        && !is_temp_voltage_or_unit_range(&low)
}

/// Classify a token span `(abs_start..abs_end)` on a data row `line` using its
/// active [`OrderingSchema`].
fn classify_in_ordering_row(
    line: &PageLine,
    schema: &OrderingSchema,
    abs_start: usize,
    abs_end: usize,
) -> RowColumnMatch {
    let chunks = row_chunks(line);
    let Some(c_idx) = chunks
        .iter()
        .position(|c| abs_start >= c.start && abs_end <= c.end)
    else {
        return RowColumnMatch::OtherNonIdentity;
    };
    let span_text: String = (abs_start..abs_end)
        .filter_map(|k| line.orig_words.get(k).map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if is_density_token(&span_text) {
        return RowColumnMatch::OtherNonIdentity;
    }
    // Single-chunk vertical-column lines (e.g. Microchip AVR datasheets where
    // `pdftotext` emits each cell on its own line) when there is no Marking
    // column in the schema, OR the first non-header row when column 0 is
    // Identity (e.g. stacked `Part Number / Marking / Package / Packing` rows
    // like `TIP31C`): accept genuine orderable codes while rejecting short AVR
    // package codes (`32A`, `28P3`, `32M1-A`, `14S1`) and ranges.
    if chunks.len() == 1
        && (col_of(schema, ColKind::Marking).is_none()
            || (schema.identity_col == 0 && line.is_first_table_row))
        && is_standalone_order_code(&span_text)
    {
        return RowColumnMatch::Identity {
            row_package: line.carried_package.0,
            row_pins: line.carried_package.1,
        };
    }
    let cols_after = schema.cols.len().saturating_sub(schema.identity_col + 1);
    let (id_chunk_idx, col_kind) = if schema.identity_col == 0 {
        if chunks.len() < 2 {
            return RowColumnMatch::OtherNonIdentity;
        }
        // Detect adjacent sibling order-code sub-columns (e.g. Diodes Inc
        // `Part Number` split into `RoHS Compliant` / `RoHS Compliant and Green`:
        // `AP3012KTR-E1  AP3012KTR-G1  E6B  G6B ...`) when the row has more
        // chunks than the header has columns, OR (defense-in-depth) when
        // `chunks.len() >= 4`, `first_code` and `next_code` share a hyphenated
        // stem (`AP3015AKTR-E1` / `AP3015AKTR-G1`), and `chunks[2]` is not a
        // package/packing token (`E6F`). Keeps `2N3906 2N3905 TO-92` unaffected.
        let first_id = chunk_identity_value(line, chunks[0]);
        let mut extra_id_cols = 0usize;
        if let Some(ref first_code) = first_id {
            let allow_hyphen_sibling = chunks.len() >= 4
                && chunks.get(2).is_some_and(|ch| {
                    let txt: String = (ch.start..ch.end)
                        .filter_map(|k| line.words.get(k).map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ");
                    package_family(&txt).is_none() && !txt.split_whitespace().any(is_packing_token)
                });
            while 1 + extra_id_cols < chunks.len() {
                let over_schema = chunks.len() > schema.cols.len() + extra_id_cols;
                let Some(next_code) = chunk_identity_value(line, chunks[1 + extra_id_cols]) else {
                    break;
                };
                if !is_sibling_order_code(first_code, &next_code) {
                    break;
                }
                let shares_hyphen_stem = {
                    let a = normalize_hyphens(first_code.trim()).to_ascii_uppercase();
                    let b = normalize_hyphens(next_code.trim()).to_ascii_uppercase();
                    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
                    a.rfind('-').is_some_and(|pos| pos >= 4 && common > pos)
                };
                if over_schema || (allow_hyphen_sibling && extra_id_cols == 0 && shares_hyphen_stem)
                {
                    extra_id_cols += 1;
                } else {
                    break;
                }
            }
        }
        let kind = if c_idx <= extra_id_cols {
            ColKind::Identity
        } else if extra_id_cols > 0
            && schema.cols.get(1) == Some(&ColKind::Marking)
            && c_idx <= 1 + 2 * extra_id_cols
        {
            // Sibling marking sub-columns match the count of sibling identity
            // sub-columns (e.g. `E6B`, `G6B` for `AP3012KTR-E1`, `AP3012KTR-G1`).
            ColKind::Marking
        } else if chunks.len() == schema.cols.len() + extra_id_cols {
            schema
                .cols
                .get(c_idx.saturating_sub(extra_id_cols))
                .copied()
                .unwrap_or(ColKind::Other)
        } else if (c_idx + 1 == chunks.len() && schema.cols.last() == Some(&ColKind::Marking))
            || (c_idx == 1 + extra_id_cols && schema.cols.get(1) == Some(&ColKind::Marking))
        {
            ColKind::Marking
        } else {
            ColKind::Other
        };
        let mapped_id = if kind == ColKind::Marking
            && extra_id_cols > 0
            && c_idx > extra_id_cols
            && c_idx <= 1 + 2 * extra_id_cols
        {
            c_idx - (1 + extra_id_cols)
        } else {
            0usize
        };
        (mapped_id, kind)
    } else if cols_after == 0 {
        if chunks.len() < 2 {
            return RowColumnMatch::OtherNonIdentity;
        }
        let id_idx = chunks.len() - 1;
        let kind = if c_idx == id_idx {
            ColKind::Identity
        } else {
            let offset_left = id_idx - c_idx;
            schema
                .identity_col
                .checked_sub(offset_left)
                .and_then(|k| schema.cols.get(k).copied())
                .unwrap_or(ColKind::Other)
        };
        (id_idx, kind)
    } else {
        // Interior identity column (e.g. Winbond `[Pkg, Density, Product Number,
        // Top Side Marking]` or Diodes `[Pkg, Temp, Condition, Part Number,
        // Marking ID, Packing]`): normally anchor from the right because PDF
        // rowspans omit leading left columns, EXCEPT when a trailing column
        // wrapped onto the next line while the leading package/density columns
        // ARE present on this line (e.g. `SOIC-8 208-mil 32M-bit W25Q32JVSSIQ`),
        // or when a Vishay-style row begins with `<order code> Yes/No ...`.
        let first_chunk_text: String = chunks.first().map_or_else(String::new, |ch| {
            (ch.start..ch.end)
                .filter_map(|k| line.orig_words.get(k).map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        });
        let first_is_alnum_order_code = chunks.first().is_some_and(|ch| {
            chunk_identity_value(line, *ch)
                .is_some_and(|v| has_letter(&v) && has_digit(&v) && package_family(&v).is_none())
        });
        let second_is_yes_no = chunks.get(1).is_some_and(|ch| {
            ch.end == ch.start + 1
                && line
                    .words
                    .get(ch.start)
                    .is_some_and(|w| matches!(w.as_str(), "yes" | "no"))
        });
        let id_idx = if chunks.len() <= cols_after {
            if chunks.len() >= 2
                && ((first_is_alnum_order_code && second_is_yes_no)
                    || (col_of(schema, ColKind::Marking).is_none()
                        && is_standalone_order_code(&first_chunk_text)))
            {
                0
            } else {
                return RowColumnMatch::OtherNonIdentity;
            }
        } else {
            let right_id_idx = chunks.len() - 1 - cols_after;
            let right_is_density = chunks.get(right_id_idx).is_some_and(|ch| {
                let txt: String = (ch.start..ch.end)
                    .filter_map(|k| line.orig_words.get(k).map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" ");
                is_density_token(&txt)
            });
            let right_has_no_digits = chunks.get(right_id_idx).is_some_and(|ch| {
                let txt: String = (ch.start..ch.end)
                    .filter_map(|k| line.orig_words.get(k).map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" ");
                !has_digit(&txt)
            });
            let leading_pkg_present = schema.cols.first() == Some(&ColKind::Package)
                && chunks.first().is_some_and(|ch| {
                    let txt: String = (ch.start..ch.end)
                        .filter_map(|k| line.orig_words.get(k).map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ");
                    package_family(&txt).is_some() || chunk_pin_count(line, *ch).is_some()
                });
            let left_anchored = chunks.len() < schema.cols.len()
                && chunks.len() > schema.identity_col
                && (leading_pkg_present || right_is_density);
            if right_has_no_digits && first_is_alnum_order_code && second_is_yes_no {
                0
            } else if right_is_density
                && right_id_idx + 1 < chunks.len()
                && chunk_identity_value(line, chunks[right_id_idx + 1]).is_some()
            {
                right_id_idx + 1
            } else if left_anchored {
                schema.identity_col
            } else {
                right_id_idx
            }
        };
        let kind = if c_idx == id_idx {
            ColKind::Identity
        } else if c_idx > id_idx {
            schema
                .cols
                .get(schema.identity_col + (c_idx - id_idx))
                .copied()
                .unwrap_or(ColKind::Other)
        } else {
            let offset_left = id_idx - c_idx;
            schema
                .identity_col
                .checked_sub(offset_left)
                .and_then(|k| schema.cols.get(k).copied())
                .unwrap_or(ColKind::Other)
        };
        (id_idx, kind)
    };
    match col_kind {
        ColKind::Identity => {
            let (row_package, row_pins) =
                extract_row_package_info(line, &chunks, Some(schema), id_chunk_idx, None);
            RowColumnMatch::Identity {
                row_package,
                row_pins,
            }
        }
        ColKind::Marking => {
            let orderable = chunks
                .get(id_chunk_idx)
                .and_then(|ch| chunk_identity_value(line, *ch));
            // Refuse bogus marking resolutions where the matched token
            // (e.g. `BAT41-TR`) has the resolved "orderable" (`BAT41`) as a
            // strict prefix followed by `-` / packaging suffix.
            if let Some(ref ord) = orderable {
                let m = normalize_hyphens(span_text.trim()).to_ascii_uppercase();
                let o = normalize_hyphens(ord.trim()).to_ascii_uppercase();
                if m.len() > o.len() && m.starts_with(&o) {
                    let tail = &m[o.len()..];
                    if tail.starts_with('-')
                        || tail.starts_with('/')
                        || tail.starts_with(' ')
                        || matches!(
                            tail,
                            "TR" | "TAP"
                                | "T1"
                                | "T1G"
                                | "T3"
                                | "T3G"
                                | "T5G"
                                | "R"
                                | "RL"
                                | "RG"
                                | "G1"
                                | "E1"
                                | "F"
                                | "P"
                                | "L0G"
                        )
                    {
                        return RowColumnMatch::OtherNonIdentity;
                    }
                }
            }
            let (row_package, row_pins) =
                extract_row_package_info(line, &chunks, Some(schema), id_chunk_idx, Some(c_idx));
            let obsolete = line
                .words
                .iter()
                .any(|w| matches!(w.as_str(), "obsolete" | "nrnd" | "eol"));
            RowColumnMatch::Marking {
                orderable,
                row_package,
                row_pins,
                obsolete,
            }
        }
        ColKind::Package | ColKind::Pins | ColKind::Other => RowColumnMatch::OtherNonIdentity,
    }
}

/// Strip decorative leading bullet/section glyphs glued to headings by PDF
/// extractors (e.g. OMRON `■Ordering Information`, `■Model Number Legend`).
fn strip_heading_bullet(w: &str) -> &str {
    w.trim_start_matches(|c: char| {
        matches!(
            c,
            '■' | '▪'
                | '▫'
                | '●'
                | '○'
                | '•'
                | '◆'
                | '◇'
                | '▸'
                | '►'
                | '▶'
                | '§'
                | '❖'
        )
    })
}

/// Whether a page's text carries an explicit ordering/packaging section
/// heading (e.g. `Ordering Information`, `Packaging Information`, `Orderable
/// Part Numbers`) so a continuation page in a flattened/single-line PDF is
/// recognized as anchored to the ordering section during fallback scan.
fn page_has_ordering_heading(words: &[String]) -> bool {
    words.windows(2).any(|w| {
        matches!(
            (strip_heading_bullet(w[0].as_str()), w[1].as_str()),
            (
                "ordering",
                "information" | "info" | "code" | "codes" | "guide" | "table"
            ) | (
                "orderable",
                "part" | "parts" | "device" | "devices" | "number" | "numbers"
            ) | ("packaging", "information" | "info")
                | ("part", "numbering")
                | ("order", "information" | "code" | "codes")
        )
    })
}

/// Broader ordering-scheme heading/context matcher covering ordering keys,
/// schemes, nomenclature, and combination rules (e.g. STM32 "Ordering
/// information scheme", Broadcom "Ordering Information", Richtek "Ordering
/// Information", "How to order", "Part numbering system").
fn page_has_ordering_heading_extended(words: &[String]) -> bool {
    if page_has_ordering_heading(words) {
        return true;
    }
    let two = words.windows(2).any(|w| {
        matches!(
            (strip_heading_bullet(w[0].as_str()), w[1].as_str()),
            (
                "ordering",
                "scheme"
                    | "key"
                    | "format"
                    | "syntax"
                    | "options"
                    | "option"
                    | "nomenclature"
                    | "designation"
                    | "matrix"
                    | "details"
                    | "part"
                    | "grid"
                    | "legend"
                    | "structure"
            ) | (
                "order",
                "scheme"
                    | "key"
                    | "entry"
                    | "entries"
                    | "option"
                    | "options"
                    | "format"
                    | "grid"
                    | "table"
                    | "guide"
            ) | ("part", "identification")
                | ("model", "numbering")
                | (
                    "product",
                    "identification" | "nomenclature" | "number" | "name"
                )
                | ("device", "nomenclature" | "ordering")
                | (
                    "packaging" | "llpackaging",
                    "specification" | "specifications"
                )
                | ("taping", "code" | "codes")
        )
    });
    if two {
        return true;
    }
    words.windows(3).any(|w| {
        matches!(
            (
                strip_heading_bullet(w[0].as_str()),
                w[1].as_str(),
                w[2].as_str()
            ),
            ("how", "to", "order")
                | ("basic", "ordering", "unit")
                | ("model", "number", "legend")
                | (
                    "part",
                    "number",
                    "scheme"
                        | "system"
                        | "format"
                        | "key"
                        | "coding"
                        | "nomenclature"
                        | "designation"
                        | "structure"
                        | "decoder"
                        | "decoding"
                        | "table"
                        | "options"
                )
        )
    })
}

/// Whether `rhs` bleeds into a sibling code assignment row after `'\n'` or `'/'`
/// (e.g. `"20\nK = 32"` or `"20 / K = 32"`).
fn rhs_has_sibling_code_assignment(rhs: &str) -> bool {
    for piece in rhs.split(['\n', '/']).skip(1) {
        let p = piece.trim();
        let Some(pos) = p.find('=').or_else(|| p.find(':')) else {
            continue;
        };
        let lhs = p[..pos].trim();
        if (1..=6).contains(&lhs.len())
            && !lhs.contains(char::is_whitespace)
            && lhs
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
            && lhs.bytes().any(|b| b.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

/// Whether a scheme assignment RHS is a clean numeric value/dimension/range
/// (e.g. `"20"`, `"48"`, `".120 [3.05]"`, `"02-40"`, `"3.3"`).
fn rhs_is_numeric_meaning(rhs: &str) -> bool {
    let norm = normalize_hyphens(rhs.trim());
    if norm.is_empty() || norm.len() > 32 || !has_digit(&norm) {
        return false;
    }
    if norm.contains('=') || norm.contains(':') {
        return false;
    }
    norm.chars().all(|c| {
        c.is_ascii_digit()
            || c.is_whitespace()
            || matches!(
                c,
                '.' | '-'
                    | '+'
                    | '/'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | ','
                    | '~'
                    | '°'
                    | '±'
                    | '"'
                    | '\''
                    | '″'
                    | '%'
            )
    })
}

/// Whether a raw page line looks like an ordering-scheme code-and-meaning row
/// (e.g. `J5: TSOT-23-5`, `33 : 3.3V`, `G: Richtek Green Policy Compliant`,
/// `C = 48 pins`, `F = 20`, `C = 48`, `STM32 = ARM-based 32-bit microcontroller`),
/// excluding ordinary prose headings/bullets like `Package: SOT23` or `Weight: 0.008 g`.
fn is_code_meaning_line(line: &str) -> bool {
    let norm = normalize_hyphens(line);
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return false;
    }
    let sep_pos = trimmed.find('=').or_else(|| trimmed.find(':'));
    let Some(pos) = sep_pos else {
        return false;
    };
    let sep = trimmed.as_bytes()[pos];
    let lhs = trimmed[..pos].trim();
    let rhs = trimmed[pos + 1..].trim();
    if lhs.is_empty() || rhs.is_empty() {
        return false;
    }
    // Reject compact timestamps / ratios like `12:30` when both sides are pure digits without spaces.
    if sep == b':'
        && is_pure_digits(lhs)
        && is_pure_digits(rhs)
        && !trimmed[pos + 1..].starts_with(char::is_whitespace)
    {
        return false;
    }
    // Code LHS must be a short uppercase/digit scheme token (e.g. `J5`, `33`,
    // `G`, `RT9080`, `C`, `6`, `072`, `STM32`), never a title-case prose label
    // like `Package`, `Weight`, `Terminals`, `Note`, `Document`.
    if !(1..=12).contains(&lhs.len()) || lhs.contains(char::is_whitespace) {
        return false;
    }
    if !lhs.bytes().all(|b| {
        b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b'/')
    }) {
        return false;
    }
    if !lhs.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let lower_lhs = lhs.to_ascii_lowercase();
    if matches!(
        lower_lhs.as_str(),
        "note"
            | "notes"
            | "page"
            | "rev"
            | "date"
            | "case"
            | "issue"
            | "scale"
            | "pin"
            | "pins"
            | "url"
            | "http"
            | "https"
    ) {
        return false;
    }
    let rhs_low = rhs.to_ascii_lowercase();
    if [
        "marking code",
        "date code",
        "last digit of year",
        "week code",
        "month",
        "year (ex",
        "assembly site",
        "lot code",
        "manufacturers' code",
        "manufacturer's code",
    ]
    .iter()
    .any(|bp| rhs_low.contains(bp))
    {
        return false;
    }
    !rhs_has_sibling_code_assignment(rhs)
        && (rhs.chars().any(char::is_alphabetic) || rhs_is_numeric_meaning(rhs))
}

/// Extract `(prefix_before_placeholder, suffix_after_placeholder)` from a
/// placeholder template token such as `PZ254V-11-XX`, `182-YYY-113R531`,
/// `FTSH-1XX-01-L-DV`, `Q13FC1350xxxx00`, `B2xxA-13-F`, `SMBJXXX(C)A-13-F`,
/// `AP21X1WG-7`, `BZV55Bx`, `FR1xG`, or `RT9080-xxGJ5`. Returns `None` for
/// complete order codes (`LM393NG`, `BSS138-7-F`) and dimensions (`5x5`, `8x6-mm`).
fn template_literal_parts(token: &str) -> Option<(String, String)> {
    let orig_clean = normalize_hyphens(
        token
            .trim()
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '[' | ']' | '"' | '\'' | '|')),
    )
    .trim_end_matches(is_trailing_footnote_mark)
    .to_string();
    let clean = orig_clean.to_lowercase();
    if clean.len() < 4 || !clean.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let bytes = clean.as_bytes();
    // Exclude dimensions (`5x5`, `6x5-mm`, `8x6-mm`) and hex literals (`0x...`).
    if clean.starts_with("0x") {
        return None;
    }
    // 1. Repeated placeholder letter runs: `xx`, `yy`, `zz`, `nn` (length >= 2).
    for &(ph_char, min_run) in &[(b'x', 2usize), (b'y', 2), (b'z', 2), (b'n', 2)] {
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == ph_char {
                let start = i;
                while i < bytes.len() && bytes[i] == ph_char {
                    i += 1;
                }
                if i - start >= min_run {
                    let prefix = clean[..start].to_string();
                    let suffix = clean[i..].to_string();
                    if !prefix.is_empty() || !suffix.is_empty() {
                        return Some((prefix, suffix));
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    // 2. Single wildcard `x` strictly between two ASCII digits (e.g. `AP21X1WG-7`),
    //    never bare `5x5` / `8x6-mm` (require a letter before the first digit).
    for i in 1..bytes.len().saturating_sub(1) {
        if bytes[i] == b'x'
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[..i].iter().any(u8::is_ascii_alphabetic)
        {
            return Some((clean[..i].to_string(), clean[i + 1..].to_string()));
        }
    }
    // 3. Single lowercase `'x'` inside an otherwise all-uppercase + digit code
    //    token (e.g. `BZV55Bx` -> `("bzv55b", "")`, `FR1xG` -> `("fr1", "g")`).
    if orig_clean.as_bytes().contains(&b'x')
        && package_family(&clean).is_none()
        && orig_clean.bytes().any(|b| b.is_ascii_uppercase())
        && orig_clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'(' | b')'))
    {
        let orig_bytes = orig_clean.as_bytes();
        let mut lower_x_pos: Option<usize> = None;
        let mut valid_case = true;
        for (idx, &b) in orig_bytes.iter().enumerate() {
            if b == b'x' {
                if lower_x_pos.is_some() {
                    valid_case = false;
                    break;
                }
                lower_x_pos = Some(idx);
            } else if b.is_ascii_lowercase() {
                valid_case = false;
                break;
            }
        }
        if valid_case
            && let Some(pos) = lower_x_pos
            && pos >= 2
            && (orig_bytes[pos - 1].is_ascii_uppercase() || orig_bytes[pos - 1].is_ascii_digit())
            && (pos + 1 == orig_bytes.len()
                || orig_bytes[pos + 1].is_ascii_uppercase()
                || orig_bytes[pos + 1].is_ascii_digit()
                || orig_bytes[pos + 1] == b'-')
        {
            return Some((clean[..pos].to_string(), clean[pos + 1..].to_string()));
        }
    }
    // 4. Explicit wildcard chars `?`, `□`, `☐` inside a code token.
    if let Some(pos) = clean.find(['?', '□', '☐']) {
        let prefix = clean[..pos].to_string();
        let after = clean[pos..].trim_start_matches(['?', '□', '☐']).to_string();
        if prefix.len() >= 2 {
            return Some((prefix, after));
        }
    }
    // 5. OMRON-style `@` wildcard (e.g. `G5V-1-@`), requiring `prefix.len() >= 2`
    //    and a digit in `prefix`, and excluding email domains (`.` after `@`).
    if let Some(pos) = clean.find('@') {
        let prefix = clean[..pos].to_string();
        let after = clean[pos..].trim_start_matches('@').to_string();
        if prefix.len() >= 2 && has_digit(&prefix) && !after.contains('.') {
            return Some((prefix, after));
        }
    }
    None
}

/// Split a placeholder template token into alternating literal chunks
/// `[L0, L1, ..., Lk]` separated by placeholder runs (e.g.
/// `172-EYY-21YRYY1` -> `["172-e", "-21", "r", "1"]`,
/// `SMBJXXX(C)A-13-F` -> `["smbj", "(c)a-13-f"]`).
/// Preserves single letters before the first repeated placeholder run so
/// `MAX232-XX` stays `["max232-", ""]` and `BZX84Cxx` stays `["bzx84c", ""]`.
fn template_literal_chunks(token: &str) -> Option<Vec<String>> {
    let orig_clean = normalize_hyphens(
        token
            .trim()
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '[' | ']' | '"' | '\'' | '|')),
    )
    .trim_end_matches(is_trailing_footnote_mark)
    .to_string();
    let clean = orig_clean.to_lowercase();
    if clean.len() < 4 || !clean.bytes().any(|b| b.is_ascii_digit()) || clean.starts_with("0x") {
        return None;
    }
    let bytes = clean.as_bytes();
    // Find the earliest repeated placeholder run (`xx`, `yy`, `zz`, `nn`, len >= 2).
    let mut first_run: Option<(usize, usize, u8)> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'x' | b'y' | b'z' | b'n') {
            let start = i;
            while i < bytes.len() && bytes[i] == b {
                i += 1;
            }
            if i - start >= 2 {
                first_run = Some((start, i, b));
                break;
            }
        } else {
            i += 1;
        }
    }
    if let Some((start, end, primary_ph)) = first_run {
        let mut chunks: Vec<String> = vec![clean[..start].to_string()];
        let tail = &clean[end..];
        let mut cur = String::new();
        let mut idx = 0usize;
        while idx < tail.len() {
            let ch = tail[idx..].chars().next().unwrap_or('\0');
            if matches!(ch, '?' | '□' | '☐' | '@') {
                chunks.push(core::mem::take(&mut cur));
                while idx < tail.len() {
                    let c2 = tail[idx..].chars().next().unwrap_or('\0');
                    if matches!(c2, '?' | '□' | '☐' | '@') {
                        idx += c2.len_utf8();
                    } else {
                        break;
                    }
                }
                continue;
            }
            let b = tail.as_bytes()[idx];
            if matches!(b, b'x' | b'y' | b'z' | b'n') {
                let rstart = idx;
                while idx < tail.len() && tail.as_bytes()[idx] == b {
                    idx += 1;
                }
                let run_len = idx - rstart;
                let is_ph =
                    run_len >= 2 || (b == primary_ph && matches!(primary_ph, b'x' | b'y' | b'z'));
                if is_ph {
                    chunks.push(core::mem::take(&mut cur));
                } else {
                    cur.push_str(&tail[rstart..idx]);
                }
                continue;
            }
            cur.push(ch);
            idx += ch.len_utf8();
        }
        chunks.push(cur);
        if chunks.len() >= 2 && chunks.iter().any(|c| !c.is_empty()) {
            return Some(chunks);
        }
    }
    if let Some(pos) = clean.find(['?', '□', '☐', '@']) {
        let first_ch = clean[pos..].chars().next().unwrap_or('\0');
        let prefix = &clean[..pos];
        let valid = if first_ch == '@' {
            prefix.len() >= 2 && has_digit(prefix) && !clean[pos..].contains('.')
        } else {
            prefix.len() >= 2
        };
        if valid {
            let mut chunks: Vec<String> = vec![prefix.to_string()];
            let mut idx = pos;
            while idx < clean.len() {
                let c = clean[idx..].chars().next().unwrap_or('\0');
                if matches!(c, '?' | '□' | '☐' | '@') {
                    idx += c.len_utf8();
                } else {
                    break;
                }
            }
            let tail = &clean[idx..];
            let mut cur = String::new();
            let mut ti = 0usize;
            while ti < tail.len() {
                let ch = tail[ti..].chars().next().unwrap_or('\0');
                if matches!(ch, '?' | '□' | '☐' | '@') {
                    chunks.push(core::mem::take(&mut cur));
                    while ti < tail.len() {
                        let c2 = tail[ti..].chars().next().unwrap_or('\0');
                        if matches!(c2, '?' | '□' | '☐' | '@') {
                            ti += c2.len_utf8();
                        } else {
                            break;
                        }
                    }
                    continue;
                }
                cur.push(ch);
                ti += ch.len_utf8();
            }
            chunks.push(cur);
            if chunks.len() >= 2 && chunks.iter().any(|c| !c.is_empty()) {
                return Some(chunks);
            }
        }
    }
    template_literal_parts(token).map(|(p, s)| vec![p, s])
}

/// Optional short prefix before `/` on a template token (e.g. `SZ/ESD5ZxxxT1G` -> `ESD5ZxxxT1G`).
fn template_slash_rhs(token: &str) -> Option<&str> {
    let trimmed = token.trim().trim_matches(|c: char| {
        matches!(
            c,
            ',' | ';' | ':' | '[' | ']' | '"' | '\'' | '|' | '(' | ')'
        )
    });
    let (lhs, rhs) = trimmed.split_once('/')?;
    if (1..=4).contains(&lhs.len())
        && lhs.bytes().all(|b| b.is_ascii_alphanumeric())
        && rhs.len() >= 4
        && has_digit(rhs)
    {
        Some(rhs)
    } else {
        None
    }
}

fn template_literal_parts_all(token: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(pair) = template_literal_parts(token) {
        out.push(pair);
    }
    if let Some(rhs) = template_slash_rhs(token)
        && let Some(pair) = template_literal_parts(rhs)
        && !out.contains(&pair)
    {
        out.push(pair);
    }
    out
}

fn template_literal_chunks_all(token: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if let Some(chunks) = template_literal_chunks(token) {
        out.push(chunks);
    }
    if let Some(rhs) = template_slash_rhs(token)
        && let Some(chunks) = template_literal_chunks(rhs)
        && !out.contains(&chunks)
    {
        out.push(chunks);
    }
    out
}

/// Extract `(prefix_before_placeholder, placeholder_run_width)` for repeated
/// placeholder runs (e.g. `182-YYY-113R531` -> `("182-", 3)`, `PZ254V-11-XX` -> `("pz254v-11-", 2)`).
fn template_placeholder_width(token: &str) -> Option<(String, usize)> {
    let clean = normalize_hyphens(
        token
            .trim()
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '[' | ']' | '"' | '\'' | '|')),
    )
    .trim_end_matches(is_trailing_footnote_mark)
    .to_lowercase();
    if clean.len() < 4 || !clean.bytes().any(|b| b.is_ascii_digit()) || clean.starts_with("0x") {
        return None;
    }
    let bytes = clean.as_bytes();
    for &(ph_char, min_run) in &[(b'x', 2usize), (b'y', 2), (b'z', 2), (b'n', 2)] {
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == ph_char {
                let start = i;
                while i < bytes.len() && bytes[i] == ph_char {
                    i += 1;
                }
                if i - start >= min_run {
                    let prefix = clean[..start].to_string();
                    let suffix = &clean[i..];
                    if !prefix.is_empty() || !suffix.is_empty() {
                        return Some((prefix, i - start));
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    if let Some(pos) = clean.find(['?', '□', '☐']) {
        let prefix = clean[..pos].to_string();
        let run_len = clean[pos..]
            .chars()
            .take_while(|c| matches!(c, '?' | '□' | '☐'))
            .count();
        if prefix.len() >= 2 && run_len >= 2 {
            return Some((prefix, run_len));
        }
    }
    None
}

fn leading_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn shares_part_prefix(stem: &str, part: &str) -> bool {
    let stem_an = leading_alnum(stem);
    if stem_an.len() < 2 {
        return false;
    }
    let part_norm = normalize_hyphens(part);
    for tok in part_norm.split_whitespace() {
        if !has_digit(tok) {
            continue;
        }
        let p_an = leading_alnum(tok);
        let common = stem_an
            .bytes()
            .zip(p_an.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if common >= 2 {
            return true;
        }
    }
    false
}

/// Detect placeholder order-code templates on `raw` (e.g. `PZ254V-11-XX`,
/// `182-YYY-...`, `FTSH-1XX-...`, `Q13FC1350xxxx00`, `B2xxA-13-F`,
/// `SMBJXXX(C)A-13-F`, `AP21X1WG-7`, `ABS07 - 32. 768 kHz -`, or
/// `(Type Number)-7-F*`) sharing >= 2 leading alphanumeric chars with `part`.
fn page_has_code_template(raw: &str, part: &str) -> bool {
    let norm = normalize_hyphens(raw);
    let low = norm.to_lowercase();
    if low.contains("(type number)")
        || low.contains("(part number)")
        || low.contains("part number-")
        || low.contains("product name-")
        || low.contains("base p/n-")
    {
        return true;
    }
    for line in norm.lines() {
        // Spaced fixed-template builder like `ABS07 - 32. 768 kHz -`.
        let trimmed = line.trim();
        if trimmed.contains(" - ") {
            let parts: Vec<&str> = trimmed.split(" - ").collect();
            if parts.len() >= 2
                && let Some(first) = parts[0].split_whitespace().last()
                && has_digit(first)
                && shares_part_prefix(first, part)
                && (trimmed.ends_with('-')
                    || parts[1..].iter().any(|p| {
                        p.contains('□') || p.contains("xx") || p.contains("XX") || has_digit(p)
                    }))
            {
                return true;
            }
        }
        // Series row + suffix pattern: `<CODE> to <CODE> -?series-<SUFFIX>` or `<CODE>-series-<SUFFIX>`.
        let line_low = trimmed.to_lowercase();
        if line_low.contains("series-") {
            let lwords: Vec<&str> = line_low
                .split_whitespace()
                .map(|w| {
                    w.trim_matches(|c: char| {
                        matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|')
                    })
                })
                .filter(|w| !w.is_empty())
                .collect();
            let has_series_suffix = lwords.iter().any(|w| {
                w.find("series-").is_some_and(|pos| {
                    (pos == 0 || w.as_bytes()[pos - 1] == b'-')
                        && !w[pos + "series-".len()..].is_empty()
                })
            });
            if has_series_suffix
                && lwords
                    .iter()
                    .any(|w| has_digit(w) && has_letter(w) && shares_part_prefix(w, part))
            {
                return true;
            }
        }
        for tok in trimmed.split_whitespace() {
            if template_literal_parts_all(tok)
                .into_iter()
                .any(|(prefix, _)| shares_part_prefix(&prefix, part))
            {
                return true;
            }
            // Trailing hyphen stem like `RT9080-`
            let clean =
                tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']'));
            if let Some(stem) = clean.strip_suffix('-')
                && stem.len() >= 3
                && has_digit(stem)
                && shares_part_prefix(stem, part)
            {
                return true;
            }
        }
    }
    false
}

/// Whether `raw` contains a numbered/lettered legend or range definition row
/// (e.g. `2.Pin位数: 02-40P`, `a. Model b. Frequency`, `-02 THRU -50`).
fn has_numbered_or_lettered_legend_or_range(raw: &str) -> bool {
    let norm = normalize_hyphens(raw);
    let mut legend_hits = 0usize;
    for line in norm.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // Range token like `02-40P` or `02~40P` or `-02 THRU -50`.
        let low = t.to_lowercase();
        if low.contains(" thru ") || low.contains(" through ") {
            return true;
        }
        for tok in
            t.split(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | ',' | ';' | '(' | ')'))
        {
            if let Some((lo, hi)) = tok.split_once('-').or_else(|| tok.split_once('~')) {
                let hi_digits: String = hi.chars().take_while(char::is_ascii_digit).collect();
                let hi_rest = &hi[hi_digits.len()..];
                if !lo.is_empty()
                    && lo.len() <= 4
                    && is_pure_digits(lo)
                    && !hi_digits.is_empty()
                    && hi_digits.len() <= 4
                    && hi_rest.len() <= 2
                    && hi_rest.chars().all(|c| c.is_ascii_alphabetic())
                    && let (Ok(a), Ok(b)) = (lo.parse::<u32>(), hi_digits.parse::<u32>())
                    && a < b
                    && b - a <= 500
                {
                    return true;
                }
            }
        }
        // Numbered or lettered legend item: `1. Series`, `2.Pin位数: ...`, `a. Model`, `b. Frequency`.
        let bytes = t.as_bytes();
        let starts_num_dot = bytes.len() >= 3
            && bytes[0].is_ascii_digit()
            && (bytes[1] == b'.' || (bytes[1].is_ascii_digit() && bytes.get(2) == Some(&b'.')));
        let starts_alpha_dot = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b'.'
            && bytes[2].is_ascii_whitespace();
        if starts_num_dot || starts_alpha_dot {
            legend_hits += 1;
            if legend_hits >= 2 || t.contains(':') || t.contains('：') {
                return true;
            }
        }
    }
    false
}

/// Whether pre-normalized `norm` contains an explicit `"base part number"` /
/// `"base p/n"` + `"suffix"` column header.
fn page_has_base_suffix_header_norm(norm: &str) -> bool {
    (norm.contains("base part number") || norm.contains("base p/n")) && norm.contains("suffix")
}

/// Whether `raw` contains an explicit `"base part number"` / `"base p/n"` +
/// `"suffix"` column header (e.g. ProTek `Base Part Number  Leadfree Suffix  Tape Suffix`).
fn page_has_base_suffix_header_raw(raw: &str) -> bool {
    page_has_base_suffix_header_norm(&collapse_norm(raw))
}

/// Whether `lines` on a page contain an explicit `"base part number"` /
/// `"base p/n"` + `"suffix"` header.
fn page_has_base_suffix_header_lines(lines: &[PageLine]) -> bool {
    lines
        .iter()
        .any(|l| page_has_base_suffix_header_raw(&l.raw))
}

/// Whether `page` carries a genuine ordering-scheme, Part-Number + Option
/// combiner, template-with-legend, or headingless decode-legend context (NOT
/// merely a complete-code ordering table or unrelated prose).
fn page_has_ordering_scheme(page: &PageTokens, raw: &str, part: &str) -> bool {
    let has_table = page.lines.iter().any(|l| l.schema.is_some());
    let has_context = has_table || page_has_ordering_heading_extended(&page.words);
    let norm = collapse_norm(raw);
    // Explicit `Base Part Number` / `Base P/N` + `Suffix` ordering combiner table.
    if (norm.contains("base part number") || norm.contains("base p/n")) && norm.contains("suffix") {
        return true;
    }
    // Stop counting `code_rows` after a `Marking Information` / `Body Marking`
    // heading so marking/date-code legends never misclassify a complete-code
    // ordering page as an ordering scheme.
    let mut in_marking_section = false;
    let mut code_rows = 0usize;
    for line in raw.lines() {
        let low = collapse_norm(line);
        let stripped =
            low.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ')' | ' '));
        let is_ordering_subhead = low.contains("ordering information")
            || low.contains("ordering scheme")
            || low.contains("part numbering")
            || low.contains("how to order");
        let is_marking_subhead = !is_ordering_subhead
            && low.len() <= 64
            && (stripped.starts_with("marking information")
                || stripped.starts_with("body marking")
                || stripped.starts_with("part marking information")
                || stripped.starts_with("package marking information")
                || stripped.starts_with("device marking information"));
        if is_ordering_subhead {
            in_marking_section = false;
        } else if is_marking_subhead {
            in_marking_section = true;
        }
        if !in_marking_section && is_code_meaning_line(line) {
            code_rows += 1;
        }
    }
    let has_template = page_has_code_template(raw, part);

    // Unparenthesized suffix-template lines (`Part Number-TP`, `Product Name-13P`,
    // `Base P/N-E3`) paired with tape/reel/packing context (MCC datasheets).
    let has_named_prefix_template = norm.contains("part number-")
        || norm.contains("product name-")
        || norm.contains("base p/n-");
    if has_named_prefix_template
        && (norm.contains("tape") || norm.contains("reel") || norm.contains("packing"))
    {
        return true;
    }

    if has_context {
        const SCHEME_PHRASES: &[&str] = &[
            "ordering scheme",
            "ordering information scheme",
            "ordering information (example)",
            "ordering grid",
            "part numbering",
            "numbering system",
            "order code structure",
            "ordering key",
            "combine with the desired option",
            "option column",
            "part number structure",
            "device nomenclature",
            "model number legend",
            "add the rated coil voltage to the model number",
            "specify the rated coil voltage",
        ];
        if SCHEME_PHRASES.iter().any(|p| norm.contains(p)) {
            return true;
        }
        // ROHM packaging specifications with `Taping code` + `Part No.` / `Type`.
        if norm.contains("taping code") && (norm.contains("part no") || norm.contains("type")) {
            return true;
        }
        // Part Number + Option combiner table (e.g. Broadcom 6N138 p. 3).
        if page
            .words
            .iter()
            .any(|w| matches!(w.as_str(), "option" | "options"))
            && (norm.contains("part number") || norm.contains("device"))
        {
            return true;
        }
        if code_rows >= 2 {
            return true;
        }
        if has_template
            && (has_numbered_or_lettered_legend_or_range(raw)
                || has_table
                || code_rows >= 1
                || norm.contains("series-")
                || norm.contains("tape")
                || norm.contains("reel")
                || norm.contains("packaging")
                || norm.contains("packing")
                || norm.contains("type number"))
        {
            return true;
        }
    }
    // Headingless decode-legend page (e.g. NorComp / Samtec connector decoders).
    const DECODE_KEYWORDS: &[&str] = &[
        "series",
        "positions",
        "plating",
        "termination",
        "lead style",
        "packaging",
        "options",
        "gender",
        "shell",
    ];
    let decode_kw_count = DECODE_KEYWORDS
        .iter()
        .filter(|kw| norm.contains(**kw))
        .count();
    code_rows >= 3 && (has_template || decode_kw_count >= 2)
}

/// Whether `raw` contains only boilerplate header/footer/URL/copyright/date/
/// page-number lines or single-word badges (`"CAD"`, `"ROHS"`) with fewer than
/// 40 content characters remaining (e.g. CID/vector-outlined ordering pages).
fn page_is_header_only_sparse(raw: &str) -> bool {
    let mut content_chars = 0usize;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("=== page ") {
            continue;
        }
        let low = t.to_ascii_lowercase();
        let is_url = low.contains("http://")
            || low.contains("https://")
            || low.contains("www.")
            || (t.len() <= 80
                && (low.contains(".com")
                    || low.contains(".org")
                    || low.contains(".net")
                    || low.contains(".co.")
                    || low.contains(".tw")
                    || low.contains(".cn")
                    || low.contains(".jp")
                    || low.contains(".de")));
        if is_url {
            continue;
        }
        if low.contains("copyright")
            || low.contains('©')
            || low.contains("all rights reserved")
            || low.contains("subject to change")
            || low.contains("confidential")
        {
            continue;
        }
        // Skip digitless company-footer boilerplate lines (e.g. Panasonic
        // `Panasonic Industry Co., Ltd. Electromechanical Control Business Division`).
        if !has_digit(t)
            && (low.contains("co., ltd.")
                || low.contains("business division")
                || low.contains("inc.")
                || low.contains("corp.")
                || low.contains("gmbh"))
        {
            continue;
        }
        // Page number, revision, or date boilerplate lines.
        let words: Vec<&str> = low.split_whitespace().collect();
        let is_page_or_rev = matches!(
            words.first().copied(),
            Some("page" | "p." | "rev" | "rev." | "revision" | "date" | "datasheet")
        ) && words.len() <= 6;
        let is_date_or_num = words.len() <= 3
            && t.chars().all(|c| {
                c.is_ascii_digit() || c.is_whitespace() || matches!(c, '/' | '-' | '.' | ',' | ':')
            });
        let is_single_badge = words.len() == 1
            && t.len() <= 8
            && t.chars().all(|c| c.is_ascii_alphabetic() || c == '-');
        if is_page_or_rev || is_date_or_num || is_single_badge {
            continue;
        }
        content_chars += t.chars().filter(|c| !c.is_whitespace()).count();
    }
    content_chars < 40
}

/// Extract the raw text belonging strictly to `target_page` from `=== page N ===`
/// delimited document text.
fn page_raw_text(text: &str, target_page: u32) -> Option<String> {
    let mut on = false;
    let mut saw_page = false;
    let mut out = String::new();
    for line in text.lines() {
        if let Some(number) = line
            .trim()
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok())
        {
            on = number == target_page;
            if on {
                saw_page = true;
            }
            continue;
        }
        if on {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    saw_page.then_some(out)
}

/// Normalize Unicode hyphens, lowercase, and collapse whitespace runs to single
/// ASCII spaces for strict verbatim-quote containment checks.
fn collapse_norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            prev_ws = false;
            match ch {
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2212}' => out.push('-'),
                c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
                c => {
                    for lc in c.to_lowercase() {
                        out.push(lc);
                    }
                }
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_quote_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

/// Normalize `\u{FFFD}` strictly between ASCII digits (`d\u{FFFD}d` -> `d.d`)
/// on extracted page text only (never on submitted quotes).
fn normalize_page_digit_fffd(s: &str) -> String {
    if !s.contains('\u{FFFD}') {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '\u{FFFD}'
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            out.push('.');
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether `quote` appears verbatim inside pre-normalized page haystack `hay`
/// (from `collapse_norm(&normalize_page_digit_fffd(page_raw))`) with strict
/// word/identifier boundaries on BOTH sides.
fn quote_verbatim_on_page_norm(hay: &str, quote: &str) -> bool {
    let q = collapse_norm(quote);
    if q.is_empty() {
        return false;
    }
    let q_starts_ident = q.chars().next().is_some_and(is_quote_ident_char);
    let q_ends_ident = q.chars().next_back().is_some_and(is_quote_ident_char);
    let mut offset = 0usize;
    while let Some(rel) = hay[offset..].find(&q) {
        let start = offset + rel;
        let end = start + q.len();
        let left_ok = !q_starts_ident
            || hay[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_quote_ident_char(c));
        let right_ok = !q_ends_ident
            || hay[end..]
                .chars()
                .next()
                .is_none_or(|c| !is_quote_ident_char(c));
        if left_ok && right_ok {
            return true;
        }
        offset = start + q.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Whether `quote` appears verbatim (modulo Unicode hyphen & whitespace
/// normalization, and `d\u{FFFD}d` -> `d.d` on `page_raw` only) on `page_raw`
/// with strict word/identifier boundaries on BOTH sides so partial substrings
/// like `"LM393N"` inside `"LM393NG"` or `"BSS138-7"` / `"-7"` inside
/// `"BSS138-7-F"` never match.
#[cfg(test)]
fn quote_verbatim_on_page(page_raw: &str, quote: &str) -> bool {
    if quote.trim().is_empty() {
        return false;
    }
    let hay = collapse_norm(&normalize_page_digit_fffd(page_raw));
    quote_verbatim_on_page_norm(&hay, quote)
}

/// Whether a line in `raw` prints `code` as a character-spaced example
/// (e.g. `3 6 . 1 1 . 9 . 0 1 2 . 4 0 1 1` for `36.11.9.012.4011`), as
/// distinct from multi-character scheme segment headings (`STM32 F 072 C B T 6`).
/// Returns the exact printed span on that line.
fn line_contains_spaced_code(raw: &str, code: &str) -> Option<String> {
    let target = normalize_hyphens(code.trim()).to_lowercase();
    if target.len() < 6 || !has_digit(&target) {
        return None;
    }
    for line in raw.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 4 {
            continue;
        }
        for start in 0..toks.len() {
            // Left boundary: must not slice out of an adjacent pure-digit/single-char run.
            if start > 0 {
                let prev = normalize_hyphens(toks[start - 1]);
                if is_pure_digits(&prev)
                    || (prev.len() == 1
                        && prev.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'))
                {
                    continue;
                }
            }
            let mut joined = String::new();
            let mut single_char_toks = 0usize;
            for (off, &tok) in toks[start..].iter().enumerate() {
                let t = normalize_hyphens(tok).to_lowercase();
                if t.is_empty()
                    || t.len() > 2
                    || !t
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                {
                    break;
                }
                if t.len() == 1 {
                    single_char_toks += 1;
                }
                joined.push_str(&t);
                if joined.len() == target.len() {
                    let end = start + off + 1;
                    let run_len = end - start;
                    let right_ok = end == toks.len() || {
                        let next = normalize_hyphens(toks[end]);
                        !(is_pure_digits(&next)
                            || (next.len() == 1
                                && next.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')))
                    };
                    if run_len >= 4
                        && single_char_toks * 4 >= run_len * 3
                        && joined == target
                        && right_ok
                    {
                        return Some(toks[start..end].join(" "));
                    }
                    break;
                }
                if joined.len() > target.len() || !target.starts_with(joined.as_str()) {
                    break;
                }
            }
        }
    }
    None
}

/// Whether `seg` lies within a printed numeric or alphanumeric series range
/// inside `quote` (e.g. `04P` in `2.Pin位数: 02-40P`, `-07` in `-02 THRU -50`,
/// `1N4728A` in `1N4728A to 1N4764A -Series-TR`). Excludes temperature/electrical
/// ranges like `-40 to 85 °C`.
fn segment_in_printed_range(seg: &str, quote: &str) -> bool {
    let seg_norm = normalize_hyphens(seg.trim()).to_lowercase();
    if seg_norm.is_empty() || !has_digit(&seg_norm) {
        return false;
    }
    fn split_num_suffix(s: &str) -> Option<(bool, u32, usize, &str)> {
        let (has_dash, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.len() > 4 {
            return None;
        }
        let suffix = &rest[digits.len()..];
        if suffix.len() > 2 || !suffix.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        let val = digits.parse::<u32>().ok()?;
        Some((has_dash, val, digits.len(), suffix))
    }
    let q = normalize_hyphens(quote).to_lowercase();
    let words: Vec<&str> = q
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']')))
        .filter(|w| !w.is_empty())
        .collect();

    if let Some((_, seg_val, _, seg_suf)) = split_num_suffix(&seg_norm) {
        // Pattern A: compact `<lo>-<hi>[suffix]` or `<lo>~<hi>[suffix]` (e.g. `02-40P`).
        for tok in q.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '=' | ':' | '：' | ',' | ';' | '(' | ')' | '[' | ']' | '/' | '|'
                )
        }) {
            if let Some((lo_s, hi_s)) = tok.split_once('-').or_else(|| tok.split_once('~'))
                && !lo_s.is_empty()
                && is_pure_digits(lo_s)
                && lo_s.len() <= 4
                && let Some((false, hi_val, _, hi_suf)) = split_num_suffix(hi_s)
                && let Ok(lo_val) = lo_s.parse::<u32>()
                && lo_val < hi_val
                && hi_val - lo_val <= 1000
                && (seg_suf == hi_suf || seg_suf.is_empty())
                && (lo_val..=hi_val).contains(&seg_val)
            {
                return true;
            }
        }
        // Pattern B: `<lo> THRU <hi>` or `<lo> TO <hi>` (e.g. `-02 THRU -50`).
        for i in 0..words.len().saturating_sub(2) {
            if !matches!(words[i + 1], "thru" | "through" | "to") {
                continue;
            }
            // Reject temperature / electrical ranges like `-40 to 85 °C`.
            if words.get(i + 3).is_some_and(|u| {
                matches!(
                    *u,
                    "°c" | "c" | "°f" | "v" | "mv" | "ma" | "a" | "mhz" | "khz" | "hz" | "mm"
                )
            }) {
                continue;
            }
            if let (Some((d1, lo_val, _, s1)), Some((d2, hi_val, _, s2))) =
                (split_num_suffix(words[i]), split_num_suffix(words[i + 2]))
                && d1 == d2
                && s1 == s2
                && lo_val < hi_val
                && hi_val - lo_val <= 1000
                && (seg_suf == s1 || seg_suf.is_empty())
                && (lo_val..=hi_val).contains(&seg_val)
            {
                return true;
            }
        }
    }

    // Pattern C: alphanumeric series range `<P><lo><S> to <P><hi><S>`
    // (same `<P>` and `<S>`, `lo < hi`, `hi - lo <= 1000`, e.g. `1N4728A to 1N4764A`).
    for i in 0..words.len().saturating_sub(2) {
        if !matches!(words[i + 1], "to" | "thru" | "through") {
            continue;
        }
        if words.get(i + 3).is_some_and(|u| {
            matches!(
                *u,
                "°c" | "c" | "°f" | "v" | "mv" | "ma" | "a" | "mhz" | "khz" | "hz" | "mm"
            )
        }) {
            continue;
        }
        let lo_w = words[i].trim_end_matches(is_trailing_footnote_mark);
        let hi_w = words[i + 2].trim_end_matches(is_trailing_footnote_mark);
        if lo_w.len() < 4
            || hi_w.len() < 4
            || !has_letter(lo_w)
            || !has_digit(lo_w)
            || !has_letter(hi_w)
            || !has_digit(hi_w)
            || !lo_w
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || !hi_w
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            continue;
        }
        let mut pref_len = lo_w
            .bytes()
            .zip(hi_w.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while pref_len > 0 && lo_w.as_bytes()[pref_len - 1].is_ascii_digit() {
            pref_len -= 1;
        }
        let lo_rem = &lo_w[pref_len..];
        let hi_rem = &hi_w[pref_len..];
        let mut suf_len = lo_rem
            .bytes()
            .rev()
            .zip(hi_rem.bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        while suf_len > 0 && lo_rem.as_bytes()[lo_rem.len() - suf_len].is_ascii_digit() {
            suf_len -= 1;
        }
        if pref_len == 0 || suf_len >= lo_rem.len() || suf_len >= hi_rem.len() {
            continue;
        }
        let p = &lo_w[..pref_len];
        let s = &lo_rem[lo_rem.len() - suf_len..];
        if !has_letter(p) && !has_letter(s) {
            continue;
        }
        let lo_num_s = &lo_rem[..lo_rem.len() - suf_len];
        let hi_num_s = &hi_rem[..hi_rem.len() - suf_len];
        if !is_pure_digits(lo_num_s) || !is_pure_digits(hi_num_s) {
            continue;
        }
        let (Ok(lo_val), Ok(hi_val)) = (lo_num_s.parse::<u32>(), hi_num_s.parse::<u32>()) else {
            continue;
        };
        if lo_val >= hi_val || hi_val - lo_val > 1000 {
            continue;
        }
        if seg_norm.len() > p.len() + s.len() && seg_norm.starts_with(p) && seg_norm.ends_with(s) {
            let seg_num_s = &seg_norm[p.len()..seg_norm.len() - s.len()];
            let width_ok = !(lo_num_s.starts_with('0') && lo_num_s.len() == hi_num_s.len())
                || seg_num_s.len() == lo_num_s.len();
            if width_ok
                && is_pure_digits(seg_num_s)
                && let Ok(seg_val) = seg_num_s.parse::<u32>()
                && (lo_val..=hi_val).contains(&seg_val)
            {
                return true;
            }
        }
    }
    false
}

/// Remove every parenthesized group `(...)` and its contents from `s`
/// (e.g. `"(c)a-13-f"` -> `"a-13-f"`).
fn strip_paren_groups(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
            }
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Whether the hyphen-normalized lowercase composed order code `composed_norm_low`
/// satisfies the fixed literal prefix and mandatory fixed suffix characters of a
/// placeholder template `(prefix, suffix)`. Optional parenthesized groups `(...)`
/// in `suffix` may be kept or omitted (e.g. `"(c)a-13-f"` accepts `"ca-13-f"` and
/// `"a-13-f"`), while mandatory fixed characters outside `(...)` (such as `"a"` in
/// `"smbjxxx(c)a-13-f"` or `"b2xxa-13-f"`) must remain present.
fn composed_matches_template(composed_norm_low: &str, prefix: &str, suffix: &str) -> bool {
    let has_ws = composed_norm_low.contains(char::is_whitespace);
    let target = if suffix.is_empty() && has_ws {
        composed_norm_low
            .split_whitespace()
            .next()
            .unwrap_or(composed_norm_low)
    } else {
        composed_norm_low
    };
    if suffix.is_empty()
        && has_ws
        && prefix.ends_with('-')
        && target == prefix.trim_end_matches('-')
        && composed_norm_low.len() > target.len()
    {
        return true;
    }
    if !target.starts_with(prefix) {
        return false;
    }
    if suffix.contains("xx")
        || suffix.contains("yy")
        || suffix.contains("zz")
        || suffix.contains("nn")
    {
        return target.len() > prefix.len();
    }
    let suffix_no_parens = suffix.replace(['(', ')'], "");
    let suffix_omit_parens = strip_paren_groups(suffix);
    [
        suffix,
        suffix_no_parens.as_str(),
        suffix_omit_parens.as_str(),
    ]
    .into_iter()
    .any(|s| target.ends_with(s) && target.len() > prefix.len() + s.len())
}

/// Whether `composed_norm_low` matches an alternating `[L0, L1, ..., Lk]`
/// template literal sequence in order with at least one placeholder character
/// between each consecutive literal (enforcing ALL interior & trailing
/// alphanumeric fixed literals, e.g. `172-EYY-21YRYY1` -> `["172-e", "-21", "r", "1"]`,
/// `SMBJXXX(C)A-13-F`, `FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX`, while treating bare
/// punctuation-only separators AFTER the last alphanumeric fixed literal — such
/// as optional trailing `-X-X` / `-@-@-@` suffixes in `FTSH-1XX-XX-X-D-X-X-X`,
/// `TSW-XXX-XX-XXX-X-XX-XXX`, `G5Q-@@@-@-@-@`, `G5V-@-@` — as optional when the
/// corresponding trailing option segments are omitted).
fn composed_matches_template_chunks(composed_norm_low: &str, chunks: &[String]) -> bool {
    if chunks.len() < 2 {
        return false;
    }
    if chunks.len() == 2 {
        return composed_matches_template(composed_norm_low, &chunks[0], &chunks[1]);
    }
    let last_alnum_idx = chunks
        .iter()
        .rposition(|c| c.chars().any(|ch| ch.is_ascii_alphanumeric()));
    let has_optional_trailing = last_alnum_idx.is_some_and(|idx| {
        idx + 1 < chunks.len()
            && chunks[idx + 1..]
                .iter()
                .all(|c| !c.chars().any(|ch| ch.is_ascii_alphanumeric()))
    });
    let last_empty = chunks.last().is_some_and(String::is_empty);
    let target = if (last_empty || has_optional_trailing)
        && composed_norm_low.contains(char::is_whitespace)
    {
        composed_norm_low
            .split_whitespace()
            .next()
            .unwrap_or(composed_norm_low)
    } else {
        composed_norm_low
    };
    if has_optional_trailing && last_alnum_idx == Some(0) {
        return composed_matches_template(composed_norm_low, &chunks[0], "");
    }
    let Some(rest) = target.strip_prefix(chunks[0].as_str()) else {
        return false;
    };
    fn match_rest(
        rest: &str,
        lits: &[String],
        optional_tail: bool,
        failed: &mut BTreeSet<(usize, usize)>,
    ) -> bool {
        let state_key = (rest.len(), lits.len());
        if failed.contains(&state_key) {
            return false;
        }
        if lits.len() == 1 {
            let lk = lits[0].as_str();
            if lk.is_empty() {
                return !rest.is_empty();
            }
            let no_parens = lk.replace(['(', ')'], "");
            let omit_parens = strip_paren_groups(lk);
            if !optional_tail {
                return [lk, no_parens.as_str(), omit_parens.as_str()]
                    .into_iter()
                    .any(|s| rest.ends_with(s) && rest.len() > s.len());
            }
            let mut variants: Vec<&str> = Vec::with_capacity(6);
            fn push_var<'a>(variants: &mut Vec<&'a str>, v: &'a str) {
                if !v.is_empty() && !variants.contains(&v) {
                    variants.push(v);
                }
            }
            for v in [lk, no_parens.as_str(), omit_parens.as_str()] {
                push_var(&mut variants, v);
                let trimmed = v.trim_end_matches('-');
                if trimmed.len() < v.len() && trimmed.chars().any(|ch| ch.is_ascii_alphanumeric()) {
                    push_var(&mut variants, trimmed);
                }
            }
            for cand in variants {
                let mut offset = 1usize;
                while offset < rest.len() {
                    if !rest.is_char_boundary(offset) {
                        offset += 1;
                        continue;
                    }
                    let Some(rel) = rest[offset..].find(cand) else {
                        break;
                    };
                    let pos = offset + rel;
                    let after = &rest[pos + cand.len()..];
                    if !after.ends_with('-') && (!cand.ends_with('-') || !after.is_empty()) {
                        return true;
                    }
                    offset = pos + cand.chars().next().map_or(1, char::len_utf8);
                }
            }
            failed.insert(state_key);
            return false;
        }
        let li = lits[0].as_str();
        if li.is_empty() {
            if rest.len() > 1 && match_rest(&rest[1..], &lits[1..], optional_tail, failed) {
                return true;
            }
            failed.insert(state_key);
            return false;
        }
        let no_parens = li.replace(['(', ')'], "");
        let omit_parens = strip_paren_groups(li);
        let mut variants: Vec<&str> = Vec::with_capacity(3);
        for v in [li, no_parens.as_str(), omit_parens.as_str()] {
            if !v.is_empty() && !variants.contains(&v) {
                variants.push(v);
            }
        }
        for cand in variants {
            let mut offset = 1usize;
            while offset < rest.len() {
                if !rest.is_char_boundary(offset) {
                    offset += 1;
                    continue;
                }
                let Some(rel) = rest[offset..].find(cand) else {
                    break;
                };
                let pos = offset + rel;
                let after = &rest[pos + cand.len()..];
                if match_rest(after, &lits[1..], optional_tail, failed) {
                    return true;
                }
                offset = pos + cand.chars().next().map_or(1, char::len_utf8);
            }
        }
        failed.insert(state_key);
        false
    }
    let mut failed = BTreeSet::new();
    if has_optional_trailing && let Some(last_idx) = last_alnum_idx {
        return match_rest(rest, &chunks[1..=last_idx], true, &mut failed);
    }
    match_rest(rest, &chunks[1..], false, &mut failed)
}

/// Extract every placeholder template literal-chunk list from tokens in
/// `quote_raw` that matches `seg_low`. When `for_enforcement` is `true`, skips
/// fragments of a space-split multi-placeholder template on the same line (such
/// as `182-YYY-1 1 3RYY 1`) where a single token's `suffix` is truncated mid-code.
fn matched_template_tokens_in_quote(
    seg_low: &str,
    quote_raw: &str,
    for_enforcement: bool,
) -> Vec<Vec<String>> {
    let quote_norm = normalize_hyphens(quote_raw);
    let mut matched: Vec<Vec<String>> = Vec::new();
    for line in quote_norm.lines() {
        let raw_toks: Vec<&str> = line.split_whitespace().collect();
        let line_template_count = raw_toks
            .iter()
            .filter(|t| !template_literal_chunks_all(t).is_empty())
            .count();
        let line_has_single_char_code = raw_toks
            .iter()
            .any(|t| t.len() == 1 && t.bytes().all(|b| b.is_ascii_alphanumeric()));
        let line_is_split_template = line_template_count >= 2 && line_has_single_char_code;
        for (k, &tok) in raw_toks.iter().enumerate() {
            for chunks in template_literal_chunks_all(tok) {
                let prefix = &chunks[0];
                let suffix = chunks.last().map_or("", String::as_str);
                let prefix_trim = prefix.trim_end_matches('-');
                let mut hit = !prefix.is_empty() && (prefix == seg_low || prefix_trim == seg_low);
                // Interior fixed literal chunks (e.g. `-21`, `21`, `r` in `172-EYY-21YRYY1`).
                if !hit && chunks.len() >= 3 {
                    for lit in &chunks[1..chunks.len() - 1] {
                        if lit.is_empty() {
                            continue;
                        }
                        let lit_trim = lit.trim_end_matches('-');
                        if lit == seg_low
                            || lit_trim == seg_low
                            || (!seg_low.starts_with('-')
                                && (lit.strip_prefix('-') == Some(seg_low)
                                    || lit_trim.strip_prefix('-') == Some(seg_low)))
                        {
                            hit = true;
                            break;
                        }
                    }
                }
                // Suffix after final placeholder: e.g. `a-13-f`, `-13-f`, `1wg-7`, `wg-7`, `-7`,
                // `ca-13-f` (from `(c)a-13-f`), `a-13-f` (omitting optional `(c)`), and `1` in `172-EYY-21YRYY1`.
                if !hit && !suffix.is_empty() {
                    let suffix_no_parens = suffix.replace(['(', ')'], "");
                    let suffix_omit_parens = strip_paren_groups(suffix);
                    let candidates = [
                        suffix,
                        suffix_no_parens.as_str(),
                        suffix_omit_parens.as_str(),
                    ];
                    for cand in candidates {
                        if cand.is_empty() {
                            continue;
                        }
                        if cand == seg_low
                            || (!seg_low.starts_with('-')
                                && cand.strip_prefix('-') == Some(seg_low))
                        {
                            hit = true;
                            break;
                        }
                        if let Some(dash_pos) = cand.find('-') {
                            let dash_tail = &cand[dash_pos..];
                            if dash_tail == seg_low
                                || (!seg_low.starts_with('-')
                                    && dash_tail.strip_prefix('-') == Some(seg_low))
                            {
                                hit = true;
                                break;
                            }
                        }
                        // Trailing suffix after leading single digit in `AP21X1WG-7` -> `WG-7`.
                        if cand.len() > 2
                            && cand.as_bytes()[0].is_ascii_digit()
                            && &cand[1..] == seg_low
                        {
                            hit = true;
                            break;
                        }
                    }
                }
                // Space-separated short alphanumeric suffix right after a template token
                // (e.g. `BZV55Bx L0G` -> `L0G`).
                if !hit && let Some(&next_raw) = raw_toks.get(k + 1) {
                    let next_clean = next_raw
                        .trim_matches(|c: char| {
                            matches!(
                                c,
                                ',' | ';' | ':' | '[' | ']' | '|' | '(' | ')' | '"' | '\''
                            )
                        })
                        .trim_end_matches(is_trailing_footnote_mark)
                        .to_lowercase();
                    if (1..=5).contains(&next_clean.len())
                        && next_clean
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-')
                        && package_family(&next_clean).is_none()
                        && !is_packing_token(&next_clean)
                        && seg_low == next_clean
                    {
                        hit = true;
                    }
                }
                if hit {
                    if for_enforcement && line_is_split_template {
                        continue;
                    }
                    if !matched.contains(&chunks) {
                        matched.push(chunks);
                    }
                }
            }
        }
    }
    matched
}

/// Whether `seg_low` matches a literal prefix, interior literal, or suffix of a
/// placeholder template token inside `quote_raw` (e.g. `B2xxA-13-F`,
/// `SMBJXXX(C)A-13-F`, `(Type Number)-7-F*`, `Part Number-TP`, `BZV55Bx L0G`,
/// `AP21X1WG-7`, `1N4728A to 1N4764A -Series-TR`, `172-EYY-21YRYY1`).
/// Takes original-case `quote_raw` so case-sensitive single-`x` templates like
/// `BZV55Bx` and `FR1xG` are recognized before lowercasing.
fn segment_matches_template_in_quote(seg_low: &str, quote_raw: &str) -> bool {
    let quote_norm = normalize_hyphens(quote_raw);
    let q_low = quote_norm.to_lowercase();
    // `(Type Number)-7-F*` / `(Part Number)-7-F*`
    for marker in ["(type number)", "(part number)"] {
        if let Some(pos) = q_low.find(marker) {
            let after = q_low[pos + marker.len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(is_trailing_footnote_mark)
                .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '|'));
            if !after.is_empty()
                && (after == seg_low
                    || (!seg_low.starts_with('-') && after.strip_prefix('-') == Some(seg_low)))
            {
                return true;
            }
        }
    }
    // Unparenthesized `Part Number-TP` / `Product Name-13P` / `Base P/N-E3`:
    // match ONLY the suffix (`-tp`/`tp`), never a prefix (keeps `MMSS9999-TP` refused).
    for marker in ["part number-", "product name-", "base p/n-"] {
        if let Some(pos) = q_low.find(marker) {
            let tail = q_low[pos + marker.len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(is_trailing_footnote_mark)
                .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '|'));
            if !tail.is_empty() {
                let with_dash = format!("-{tail}");
                if seg_low == with_dash || (!seg_low.starts_with('-') && seg_low == tail) {
                    return true;
                }
            }
        }
    }
    // Series suffix pattern `-series-<SUFFIX>` / `series-<SUFFIX>` (e.g. `-Series-TR`):
    // match ONLY the exact suffix (`-tr` / `tr`).
    for tok in q_low.split_whitespace() {
        let clean = tok
            .trim_end_matches(is_trailing_footnote_mark)
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '|' | '(' | ')' | '[' | ']'));
        if let Some(pos) = clean.find("series-")
            && (pos == 0 || clean.as_bytes()[pos - 1] == b'-')
        {
            let tail = &clean[pos + "series-".len()..];
            if !tail.is_empty()
                && tail
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '/'))
            {
                let with_dash = format!("-{tail}");
                if seg_low == with_dash || (!seg_low.starts_with('-') && seg_low == tail) {
                    return true;
                }
            }
        }
    }
    !matched_template_tokens_in_quote(seg_low, &quote_norm, false).is_empty()
}

/// Whether `seg` matches a space-separated fixed template literal chunk inside
/// `quote` (e.g. `32.768KHZ` vs `ABS07 - 32. 768 kHz -` or `32. 768 kHz`).
/// Requires embedded whitespace in `q_low` and at least one letter in `seg_low`
/// so bare pure-digit tokens like `"3000"` never match themselves.
fn has_spaced_template_chunk(q_low: &str, seg_low: &str) -> bool {
    if seg_low.len() < 4
        || !has_digit(seg_low)
        || !has_letter(seg_low)
        || !q_low.chars().any(char::is_whitespace)
    {
        return false;
    }
    let whole_compact: String = q_low.chars().filter(|c| !c.is_whitespace()).collect();
    if whole_compact == seg_low {
        return true;
    }
    for chunk in q_low
        .split(" - ")
        .flat_map(|c| c.split(['=', ':', ',', ';', '|', '/']))
    {
        let stripped = chunk.trim().trim_end_matches(" -").trim_start_matches("- ");
        let compact: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
        if compact == seg_low {
            return true;
        }
    }
    false
}

/// Expand an alphanumeric device-name token (`has_letter && has_digit`,
/// `!is_density_token`, `package_family.is_none()`, not a numeric+unit value)
/// into its canonical lowercase forms:
/// - Optional parenthesized infix/suffix `(X)` (1..=3 ASCII alnum chars):
///   `SMBJ22(C)A` -> `["smbj22ca", "smbj22a", "smbj22"]`.
/// - Slash-appended optional suffix / shorthand:
///   `B240/A` -> `["b240", "b240a"]`, `LM311D/DT` -> `["lm311d", "lm311dt"]`.
fn expand_device_token(tok: &str) -> Vec<String> {
    let mut clean = normalize_hyphens(tok.trim())
        .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '[' | ']' | '|' | '"' | '\''))
        .trim_end_matches(is_trailing_footnote_mark)
        .to_lowercase();
    if let Some(inner) = clean.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
        && !inner.contains(['(', ')'])
    {
        clean = inner.to_string();
    }
    let bare = clean.replace(['(', ')'], "");
    if bare.len() < 3
        || !has_letter(&bare)
        || !has_digit(&bare)
        || is_density_token(&bare)
        || package_family(&bare).is_some()
        || is_numeric_with_unit(&bare)
        || !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/' | '(' | ')'))
    {
        return Vec::new();
    }
    let mut work: Vec<String> = Vec::new();
    if clean.contains('(') || clean.contains(')') {
        let Some(open) = clean.find('(') else {
            return Vec::new();
        };
        let Some(rel_close) = clean[open + 1..].find(')') else {
            return Vec::new();
        };
        let close = open + 1 + rel_close;
        let before = &clean[..open];
        let inner = &clean[open + 1..close];
        let after = &clean[close + 1..];
        if before.is_empty()
            || !(1..=3).contains(&inner.len())
            || !inner.bytes().all(|b| b.is_ascii_alphanumeric())
            || after.contains(['(', ')'])
        {
            return Vec::new();
        }
        let with_x = format!("{before}{inner}{after}");
        let without_x = format!("{before}{after}");
        work.push(with_x);
        if !work.contains(&without_x) {
            work.push(without_x);
        }
        if has_letter(before)
            && has_digit(before)
            && (1..=2).contains(&after.len())
            && after.bytes().all(|b| b.is_ascii_alphabetic())
            && !work.iter().any(|w| w == before)
        {
            work.push(before.to_string());
        }
    } else {
        work.push(clean);
    }
    let mut out: Vec<String> = Vec::new();
    for item in work {
        if item.contains('/') {
            for exp in expand_slash_shorthand(&item) {
                if !out.contains(&exp) {
                    out.push(exp);
                }
            }
        } else if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Extract exact placeholder fill(s) from an alphanumeric device-name token
/// `dev_tok` matched against ordering-page placeholder templates `(prefix, suffix)`
/// (e.g. `SMBJ22(C)A` vs `SMBJXXX(C)A-13-F` -> `["22"]`,
/// `B240/A` vs `B2xxA-13-F` -> `["40"]`, `ESD5Z3.3T1G` vs `ESD5ZxxxT1G` -> `["3.3"]`).
fn extract_template_fills(dev_tok: &str, templates: &[(String, String)]) -> Vec<String> {
    if templates.is_empty() {
        return Vec::new();
    }
    let expanded = expand_device_token(dev_tok);
    if expanded.is_empty() {
        return Vec::new();
    }
    let mut fills: Vec<String> = Vec::new();
    for (prefix, suffix) in templates {
        if prefix.len() < 2 {
            continue;
        }
        let suffix_no_parens = suffix.replace(['(', ')'], "");
        let suffix_omit_parens = strip_paren_groups(suffix);
        let mut sfx_cands: Vec<&str> = Vec::new();
        for s in [
            suffix.as_str(),
            suffix_no_parens.as_str(),
            suffix_omit_parens.as_str(),
        ] {
            if !sfx_cands.contains(&s) {
                sfx_cands.push(s);
            }
            if let Some(dash) = s.find('-') {
                let before_dash = &s[..dash];
                if !sfx_cands.contains(&before_dash) {
                    sfx_cands.push(before_dash);
                }
            }
        }
        for dev in &expanded {
            let Some(after_pref) = dev.strip_prefix(prefix.as_str()) else {
                continue;
            };
            for &sfx in &sfx_cands {
                let fill_opt = if sfx.is_empty() {
                    (suffix.is_empty() || suffix.starts_with('-')).then_some(after_pref)
                } else {
                    after_pref.strip_suffix(sfx)
                };
                if let Some(fill) = fill_opt
                    && !fill.is_empty()
                    && fill.len() <= 8
                    && fill
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                    && !fills.iter().any(|f| f == fill)
                {
                    fills.push(fill.to_string());
                }
            }
        }
    }
    fills
}

/// Whether the suffix after `<base>-` in a scheme template token (e.g.
/// `RT9080-xxGJ5` or `RT9080-`) is a scheme placeholder rather than a complete
/// orderable variant suffix (like `-7-F` in `BSS138-7-F`).
fn is_scheme_template_suffix(suffix: &str) -> bool {
    suffix.is_empty()
        || suffix.contains("xx")
        || suffix.contains("yy")
        || suffix.contains("zz")
        || suffix.contains("nn")
        || suffix.contains('?')
        || suffix.contains('*')
}

/// Whether `seg_text` appears as a whole printed code token inside `quote`
/// (never as a substring of prose or sliced out of a complete hyphenated order
/// code like `"BSS138-7-F"`).
fn segment_token_in_quote(seg_text: &str, quote: &str) -> bool {
    segment_token_in_quote_with_templates(seg_text, quote, &[])
}

fn segment_token_in_quote_with_templates(
    seg_text: &str,
    quote: &str,
    templates: &[(String, String)],
) -> bool {
    let seg = normalize_hyphens(seg_text.trim()).to_lowercase();
    if seg.is_empty() {
        return false;
    }
    let quote_norm = normalize_hyphens(quote);
    let q = quote_norm.to_lowercase();
    // Parenthesized option segment like `(TU)` (e.g. `EL817S1(TU)` in `S1 (TU) Surface mount...`).
    if seg.starts_with('(') && seg.ends_with(')') && seg.len() >= 3 && q.contains(&seg) {
        return true;
    }
    // Alphanumeric device-name token expansion (`SMBJ22(C)A` -> `smbj22a`/`smbj22ca`/`smbj22`,
    // `B240/A` -> `b240`/`b240a`) or exact template placeholder fill inside a device-name token.
    for raw_tok in quote_norm.split_whitespace() {
        if expand_device_token(raw_tok).iter().any(|e| e == &seg) {
            return true;
        }
        if !templates.is_empty()
            && extract_template_fills(raw_tok, templates)
                .iter()
                .any(|f| f == &seg)
        {
            return true;
        }
    }
    // Spaced example code like `3 6 . 1 1 . 9 . 0 1 2 . 4 0 1 1`: collapse
    // single-char spaced tokens when >= 50% of tokens are 1 char long.
    let ws_toks: Vec<&str> = q.split_whitespace().collect();
    if ws_toks.len() >= 6 {
        let single_chars = ws_toks.iter().filter(|t| t.len() == 1).count();
        let all_code_chars = ws_toks.iter().all(|t| {
            t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        });
        if all_code_chars && single_chars * 2 >= ws_toks.len() {
            let collapsed: String = ws_toks.concat();
            if collapsed.split(['.', '-', ':']).any(|part| part == seg) {
                return true;
            }
        }
    }
    for tok in q.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '=' | ':'
                    | '：'
                    | ','
                    | ';'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '/'
                    | '|'
                    | '•'
                    | '·'
                    | '"'
                    | '\''
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{201C}'
                    | '\u{201D}'
            )
    }) {
        let tok = tok.trim_end_matches(is_trailing_footnote_mark);
        if tok.is_empty() {
            continue;
        }
        if tok == seg {
            return true;
        }
        // Option-column entry like `-000E (RoHS)` when segment is `000E`.
        if !seg.starts_with('-')
            && let Some(rest) = tok.strip_prefix('-')
            && rest == seg
        {
            return true;
        }
        // Base family prefix in a scheme template like `RT9080-xxGJ5` or `RT9080-`.
        if !seg.contains('-')
            && let Some(rest) = tok.strip_prefix(&seg)
            && let Some(after_dash) = rest.strip_prefix('-')
            && is_scheme_template_suffix(after_dash)
        {
            return true;
        }
    }
    if segment_matches_template_in_quote(&seg, &quote_norm) {
        return true;
    }
    if segment_in_printed_range(&seg, &q) {
        return true;
    }
    if has_spaced_template_chunk(&q, &seg) {
        return true;
    }
    false
}

/// Check a single line of a scheme quote for code-and-meaning or option-row structure.
fn line_is_scheme_row(seg: &str, trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    // 1. Explicit code-and-meaning row: `<seg> [= :] <meaning>`
    //    (e.g. `J5: TSOT-23-5`, `33 : 3.3V`, `C = 48 pins`, `F = 20`, `C = 48`).
    if let Some(pos) = trimmed.find('=').or_else(|| trimmed.find(':')) {
        let lhs = trimmed[..pos].trim().to_lowercase();
        let rhs = trimmed[pos + 1..].trim();
        let rhs_ok = !rhs.is_empty()
            && !rhs_has_sibling_code_assignment(rhs)
            && (rhs.chars().any(char::is_alphabetic) || rhs_is_numeric_meaning(rhs));
        if rhs_ok
            && (lhs == seg
                || lhs.strip_prefix('-') == Some(seg)
                || lhs
                    .split(['/', ',', ' '])
                    .any(|t| !t.is_empty() && (t == seg || t.strip_prefix('-') == Some(seg))))
        {
            return true;
        }
    }
    // 2. Option/scheme row where the leading code token IS `seg` (or `-{seg}`,
    //    optionally wrapped in ASCII/Unicode quotes like `“A” or blank`)
    //    followed by descriptive option/attribute words (e.g. `-000E no option`,
    //    `-000E (RoHS)`, `T LQFP`, `6 Industrial -40 to 85`), OR parenthesized
    //    option-table row like `S1 (TU) Surface mount...`.
    let strip_quotes = |s: &str| {
        s.trim_matches(|c: char| {
            matches!(
                c,
                '(' | ')'
                    | '['
                    | ']'
                    | ','
                    | ';'
                    | '"'
                    | '\''
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{201C}'
                    | '\u{201D}'
            )
        })
        .trim_end_matches(is_trailing_footnote_mark)
        .to_lowercase()
    };
    let toks: Vec<&str> = trimmed.split_whitespace().collect();
    if let Some(&first) = toks.first() {
        let first_low = strip_quotes(first);
        let rest = &toks[1..];
        let seg_unwrapped = seg
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(seg);
        let leads_with_seg = first_low == seg
            || first_low == seg_unwrapped
            || (!seg.starts_with('-') && first_low.strip_prefix('-') == Some(seg));
        let pure_digit_rest = rest.iter().filter(|w| is_pure_digits(w)).count();
        let rest_is_bare_numeric_series = is_pure_digits(&first_low)
            && pure_digit_rest >= 2
            && rest
                .iter()
                .filter(|w| w.chars().any(char::is_alphabetic))
                .all(|w| w.len() <= 2);
        // Reject horizontal packaging-table tail slices like `T146 180 8 3000 E42`
        // where `>= 2` bare numeric columns are followed only by a short
        // alphanumeric marking code (`E42`) rather than a descriptive meaning.
        let rest_is_numeric_plus_marking = pure_digit_rest >= 2
            && rest.iter().all(|w| {
                let wl = strip_quotes(w);
                is_pure_digits(&wl)
                    || (wl.len() <= 4
                        && has_digit(&wl)
                        && wl.bytes().all(|b| b.is_ascii_alphanumeric())
                        && !is_numeric_with_unit(&wl))
            });
        if leads_with_seg
            && !rest.is_empty()
            && !rest_is_bare_numeric_series
            && !rest_is_numeric_plus_marking
            && (rest.iter().any(|w| w.chars().any(char::is_alphabetic))
                || (!(is_pure_digits(&first_low) && rest.iter().all(|w| is_pure_digits(w)))
                    && rhs_is_numeric_meaning(&rest.join(" "))))
        {
            return true;
        }
        // Label-prefixed rows with `"taping code"` / `"package code"` / `"ordering code"` + `seg`
        // (e.g. ROHM `Taping code TR`, `Package code T106`).
        if toks.windows(3).any(|w| {
            let k0 = strip_quotes(w[0]);
            let k1 = strip_quotes(w[1]);
            let val = strip_quotes(w[2]);
            matches!(k0.as_str(), "taping" | "package" | "ordering")
                && k1 == "code"
                && (val == seg || (!seg.starts_with('-') && val.strip_prefix('-') == Some(seg)))
        }) {
            return true;
        }
        // Parenthesized option token in 2nd position of an option-table row
        // (e.g. `S1 (TU) Surface mount...`).
        if seg.starts_with('(')
            && seg.ends_with(')')
            && toks.len() >= 3
            && (1..=8).contains(&first_low.len())
            && first_low
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && toks[1].to_lowercase() == seg
            && toks[2..].iter().any(|w| w.chars().any(char::is_alphabetic))
        {
            return true;
        }
        // Trailing suffix column row (e.g. `3,000/Tape & Reel -7`).
        if toks.len() >= 2
            && let Some(&last) = toks.last()
        {
            let last_low = strip_quotes(last);
            let is_dash_suffix = seg.starts_with('-') || last_low.starts_with('-');
            let ends_with_seg = last_low == seg
                || (!seg.starts_with('-') && last_low.strip_prefix('-') == Some(seg));
            if is_dash_suffix
                && ends_with_seg
                && toks[..toks.len() - 1]
                    .iter()
                    .any(|w| w.chars().any(char::is_alphabetic))
            {
                return true;
            }
        }
    }
    false
}

/// Verify that a non-separator segment's `quote` comes from a genuine
/// code-and-meaning row, an option-column row, a printed template/range, or
/// (for the leading base device segment only) a base part-number
/// column/template — never an isolated page number (`"7"`), an arbitrary
/// complete-code table row, or a multi-row sibling bleed (`"F = 20\nK = 32"`).
fn segment_quote_is_scheme_row(seg_text: &str, quote: &str, is_first_segment: bool) -> bool {
    let seg = normalize_hyphens(seg_text.trim()).to_lowercase();
    let norm = normalize_hyphens(quote);
    let trimmed = norm.trim();
    if seg.is_empty() || trimmed.is_empty() {
        return false;
    }
    // Reject multi-line/slash bleed containing a DIFFERENT code's `CODE = VAL` assignment.
    if let Some(pos) = trimmed.find('=').or_else(|| trimmed.find(':'))
        && rhs_has_sibling_code_assignment(trimmed[pos + 1..].trim())
    {
        return false;
    }
    if trimmed.contains('\n') {
        let mut has_other_assignment = false;
        for line in trimmed.lines() {
            let l = line.trim();
            if let Some(pos) = l.find('=').or_else(|| l.find(':')) {
                let lhs = l[..pos].trim();
                let lhs_low = lhs.to_lowercase();
                if (1..=6).contains(&lhs.len())
                    && !lhs.contains(char::is_whitespace)
                    && lhs.bytes().all(|b| {
                        b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                    })
                    && lhs.bytes().any(|b| b.is_ascii_alphanumeric())
                    && lhs_low != seg
                    && lhs_low.strip_prefix('-') != Some(seg.as_str())
                {
                    has_other_assignment = true;
                }
            }
        }
        if has_other_assignment {
            return false;
        }
    }
    if line_is_scheme_row(&seg, trimmed) {
        return true;
    }
    // Check per-line in multi-line quotes (e.g. `Internal code\n“A” or blank`).
    if trimmed.contains('\n') && trimmed.lines().any(|l| line_is_scheme_row(&seg, l.trim())) {
        return true;
    }
    let q_low = trimmed.to_lowercase();
    if segment_matches_template_in_quote(&seg, trimmed) {
        return true;
    }
    if segment_in_printed_range(&seg, &q_low) {
        return true;
    }
    if has_spaced_template_chunk(&q_low, &seg) {
        return true;
    }
    // Spaced example code like `3 6 . 1 1 . 9 . 0 1 2 . 4 0 1 1`.
    let ws_toks: Vec<&str> = q_low.split_whitespace().collect();
    if ws_toks.len() >= 6
        && ws_toks.iter().filter(|t| t.len() == 1).count() * 2 >= ws_toks.len()
        && ws_toks.iter().all(|t| {
            t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        })
        && segment_token_in_quote(seg_text, quote)
    {
        return true;
    }
    // 3. Base device family segment (first non-separator segment only):
    //    a standalone part-number column entry (`6N138`, `6N138 / 6N139`) or
    //    scheme template (`RT9080-xxGJ5`, `RT9080-`).
    if is_first_segment && seg.len() >= 2 && seg.chars().any(char::is_alphabetic) {
        return segment_token_in_quote(seg_text, quote);
    }
    false
}

fn normalize_scheme_seg_text(raw: &str) -> String {
    if !raw.is_empty() && raw.chars().all(|c| c == ' ') {
        " ".into()
    } else {
        normalize_hyphens(raw.trim())
    }
}

fn is_literal_separator(seg_text: &str) -> bool {
    if !seg_text.is_empty() && seg_text.chars().all(|c| c == ' ') {
        return true;
    }
    matches!(
        normalize_hyphens(seg_text.trim()).as_str(),
        "-" | "/" | "(" | ")" | "."
    )
}

/// Extract any package family and explicit pin count(s) stated in an ordering
/// scheme segment quote (e.g. `"C = 48/49 pins"` -> `(None, [48, 49])`,
/// `"T = LQFP"` -> `(Some("qfp"), [])`, `"H = LQFP-64"` -> `(Some("qfp"), [64])`).
fn extract_quote_package_and_pins(quote: &str) -> (Option<&'static str>, Vec<u32>) {
    let norm = normalize_hyphens(quote);
    let fam = package_family(&norm);
    let mut pins: Vec<u32> = Vec::new();
    let push_pin = |pins: &mut Vec<u32>, n: u32| {
        if (2..=512).contains(&n) && !pins.contains(&n) {
            pins.push(n);
        }
    };
    let tokens: Vec<String> = norm
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '=' | ':' | ',' | ';' | '(' | ')' | '[' | ']' | '|' | '"' | '\''
                )
        })
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect();
    for (i, tok) in tokens.iter().enumerate() {
        // 1. Package token with hyphenated pin count (`lqfp-64`, `tsot-23-5`, `dip-8`).
        if package_family(tok).is_some() {
            if let Some(n) = package_token_pins(tok) {
                push_pin(&mut pins, n);
            } else if !tok.contains('-') {
                // Glued trailing digits on non-numeric-outline packages (`lqfp64`, `qfn48`, `tssop16`).
                let prefix_end = tok.find(|c: char| c.is_ascii_digit()).unwrap_or(tok.len());
                let prefix = &tok[..prefix_end];
                let suffix = &tok[prefix_end..];
                if !matches!(prefix, "sot" | "tsot" | "to" | "sc" | "sod" | "do")
                    && let Some(n) = parse_pin_segment(suffix)
                {
                    push_pin(&mut pins, n);
                }
            }
        }
        // 2. Hyphenated `<N>-pin` / `<N>-lead` token (e.g. `48-pin`, `64-lead`, `64-pin/68-pin`).
        for sub in tok.split('/') {
            if let Some(head) = sub
                .strip_suffix("-pin")
                .or_else(|| sub.strip_suffix("-pins"))
                .or_else(|| sub.strip_suffix("-lead"))
                .or_else(|| sub.strip_suffix("-leads"))
                && let Ok(n) = head.parse::<u32>()
            {
                push_pin(&mut pins, n);
            }
        }
        if let Some(head) = tok
            .strip_suffix("-pin")
            .or_else(|| tok.strip_suffix("-pins"))
            .or_else(|| tok.strip_suffix("-lead"))
            .or_else(|| tok.strip_suffix("-leads"))
        {
            for part in head.split('/') {
                if let Ok(n) = part.parse::<u32>() {
                    push_pin(&mut pins, n);
                }
            }
        }
        // 3. Separate `<N> pins` / `<N>/<M> pins` / `<N> pins/<M> pins` / `<N> leads` phrase.
        if (matches!(tok.as_str(), "pin" | "pins" | "lead" | "leads")
            || matches!(
                tok.split('/').next(),
                Some("pin" | "pins" | "lead" | "leads")
            ))
            && i > 0
        {
            for part in tokens[i - 1].split('/') {
                if let Ok(n) = part.parse::<u32>() {
                    push_pin(&mut pins, n);
                }
            }
        }
    }
    (fam, pins)
}

fn collapse_spaces(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether `concatenated` matches the requested canonical order code in
/// `state.part` (case-insensitive, with Unicode hyphen normalization and
/// space-collapsed comparison for spaced codes like `BZV55B5V1 L0G`).
fn matches_requested_order_code(part: &str, concatenated: &str) -> bool {
    let want_last = normalize_hyphens(crate::part_number(part));
    if want_last.eq_ignore_ascii_case(concatenated) {
        return true;
    }
    let concat_compact = collapse_spaces(concatenated);
    if !concat_compact.is_empty()
        && collapse_spaces(&want_last).eq_ignore_ascii_case(&concat_compact)
    {
        return true;
    }
    let words: Vec<String> = part.split_whitespace().map(normalize_hyphens).collect();
    for start in 0..words.len() {
        let suffix = words[start..].join(" ");
        if suffix.eq_ignore_ascii_case(concatenated)
            || (!concat_compact.is_empty()
                && collapse_spaces(&suffix).eq_ignore_ascii_case(&concat_compact))
        {
            return true;
        }
    }
    false
}

/// Whether a lowercase word is a physical/electrical/photometric measurement or
/// range with an attached unit suffix (e.g. `560-1440mcd`, `112.5-450mcd`,
/// `3.3v`, `100ma`, `2.54mm`) rather than a manufacturer order code.
fn is_measurement_unit_token(w: &str) -> bool {
    let clean = normalize_hyphens(w);
    let trimmed = clean.trim_start_matches(['+', '-', '±', '~']);
    if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some(unit_pos) =
        trimmed.find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-' | '~' | '+' | '±'))
    else {
        return false;
    };
    let unit = &trimmed[unit_pos..];
    matches!(
        unit,
        "v" | "mv"
            | "kv"
            | "uv"
            | "µv"
            | "μv"
            | "vdc"
            | "vac"
            | "a"
            | "ma"
            | "ua"
            | "µa"
            | "μa"
            | "na"
            | "ka"
            | "w"
            | "mw"
            | "kw"
            | "uw"
            | "hz"
            | "khz"
            | "mhz"
            | "ghz"
            | "mm"
            | "um"
            | "µm"
            | "μm"
            | "nm"
            | "cm"
            | "mil"
            | "in"
            | "pf"
            | "nf"
            | "uf"
            | "µf"
            | "μf"
            | "mf"
            | "f"
            | "nh"
            | "uh"
            | "µh"
            | "μh"
            | "mh"
            | "h"
            | "s"
            | "ms"
            | "us"
            | "µs"
            | "μs"
            | "ns"
            | "ps"
            | "ohm"
            | "kohm"
            | "mohm"
            | "ω"
            | "kω"
            | "mω"
            | "mcd"
            | "cd"
            | "lm"
            | "lux"
            | "db"
            | "dbm"
            | "ppm"
            | "c"
            | "°c"
            | "°f"
            | "k"
            | "pcs"
            | "kpcs"
    )
}

/// Whether `page_tok` contains a complete text ordering table (detected table
/// schema with alphanumeric order-code identity rows, or repeated tabular rows
/// containing genuine alphanumeric order codes rather than measurement units).
fn page_has_complete_order_code_rows(page_tok: &PageTokens) -> bool {
    for line in &page_tok.lines {
        if let Some(ref sch) = line.schema {
            let chunks = row_chunks(line);
            if let Some(id_ch) = chunks.get(sch.identity_col) {
                let span: String = (id_ch.start..id_ch.end)
                    .filter_map(|k| line.orig_words.get(k).map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" ");
                if span.len() >= 4
                    && has_letter(&span)
                    && has_digit(&span)
                    && !is_density_token(&span)
                    && package_family(&span).is_none()
                {
                    return true;
                }
            }
        }
    }
    let word_lines: Vec<Vec<String>> = page_tok.lines.iter().map(|l| l.words.clone()).collect();
    if let Some((rows_shape, _)) = table_of(&word_lines) {
        let genuine_rows = page_tok
            .lines
            .iter()
            .filter(|l| l.words.len() >= 2 && shape(&l.words) == rows_shape)
            .filter(|l| {
                l.words.iter().any(|w| {
                    class(w) == 'c'
                        && w.len() >= 4
                        && !is_density_token(w)
                        && package_family(w).is_none()
                        && !is_measurement_unit_token(w)
                })
            })
            .count();
        if genuine_rows >= 2 {
            return true;
        }
    }
    false
}

/// Whether a page is sparse artwork / diagram text (`< 150` non-whitespace
/// chars with zero complete order-code rows and fewer than 2 prose sentences)
/// or unsearchable / header-only.
fn page_is_sparse_for_artwork(raw: &str, page_tok: &PageTokens) -> bool {
    if !crate::searchable(raw) || page_is_header_only_sparse(raw) {
        return true;
    }
    if page_has_complete_order_code_rows(page_tok) {
        return false;
    }
    let non_ws = raw.chars().filter(|c| !c.is_whitespace()).count();
    if non_ws >= 150 {
        return false;
    }
    let prose_lines = page_tok
        .lines
        .iter()
        .filter(|l| l.words.len() >= 6 && is_prose_header_line(&l.words))
        .count();
    prose_lines < 2
}

/// Early fail-fast admissibility check run immediately after step 1 (`pages` +
/// `read`): proceeds normally if the cited ordering page prints the requested
/// MPN verbatim (or hyphen-normalized) OR contains an ordering-information /
/// ordering-scheme table OR is sparse/OCR-corrupted without complete order-code
/// rows (deferring to `part.number`); otherwise flags immediately so the author
/// can revise the ordering page or stop early instead of failing at `part.publish`.
pub fn check_early_ordering_admissibility(state: &State, text: &str) -> EarlyOrderingCheck {
    let page = state.pages.ordering;
    if page == 0 {
        return EarlyOrderingCheck::Admissible;
    }
    let Some(raw) = page_raw_text(text, page) else {
        return EarlyOrderingCheck::Admissible;
    };
    if !crate::searchable(&raw) || page_is_header_only_sparse(&raw) {
        return EarlyOrderingCheck::Admissible;
    }
    let pages = pages_of(text);
    let Some(page_tok) = pages.iter().find(|p| p.page == page) else {
        return EarlyOrderingCheck::Admissible;
    };
    if page_is_sparse_for_artwork(&raw, page_tok)
        || (raw.contains('\u{FFFD}') && !page_has_complete_order_code_rows(page_tok))
    {
        return EarlyOrderingCheck::Admissible;
    }
    if !number_decision(state, text, page).candidates.is_empty() {
        return EarlyOrderingCheck::Admissible;
    }
    if page_has_ordering_scheme(page_tok, &raw, &state.part) {
        return EarlyOrderingCheck::Admissible;
    }
    // A cited ordering/packaging table page (which may list sibling orderables
    // or continue onto `page + 1`, fetched by `pub-read`) is admissible.
    if page_has_ordering_table_continuation(&raw) {
        return EarlyOrderingCheck::Admissible;
    }
    EarlyOrderingCheck::Inadmissible {
        page,
        reason: format!(
            "Neither \"{}\" nor an ordering-information/ordering-scheme table was found on cited ordering page {} of {}.",
            state.part,
            page,
            state.pages.ordering_doc()
        ),
    }
}

fn page_has_ordering_table_continuation(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if [
        "orderable part",
        "ordering information",
        "packaging information",
        "packaging specification",
        "llpackaging specification",
        "taping code",
        "basic ordering unit",
        "order code",
        "orderable device",
        "ordering code",
        "ordering grid",
        "part identification",
        "product number",
        "how to order",
        "model number legend",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    (lower.contains("part number-")
        || lower.contains("product name-")
        || lower.contains("base p/n-"))
        && (lower.contains("tape") || lower.contains("reel") || lower.contains("packing"))
}

/// Surface the early ordering-page admissibility card right after `read`,
/// allowing the author to revise `pages.ordering` (`B7` style), stop early,
/// or explicitly continue anyway.
pub fn start_early_ordering_check(state: &mut State, page: u32, reason: String) -> Vec<Request> {
    let decision = Decision {
        id: "pages/ordering-admissibility".into(),
        kind: crate::KIND_PAGES.into(),
        question: crate::pins::cut(format!(
            "{reason} Submit a corrected ordering page number (e.g. {{\"fields\":{{\"ordering\":\"124\"}}}}), stop now, or continue anyway?"
        )),
        candidates: vec![
            Candidate {
                value: "stop".into(),
                title: crate::pins::cut(format!(
                    "Stop now — order code and ordering scheme absent from page {page}"
                )),
                evidence: vec![on_page(state, page, "ordering page check", &reason)],
            },
            Candidate {
                value: "continue".into(),
                title: "Continue anyway — search the full datasheet at publish".into(),
                evidence: vec![on_page(state, page, "ordering page check", &reason)],
            },
        ],
        answer: None,
        status: Status::Person,
    };
    state.asking = Some(decision);
    ask(state, "pub-ordering-early", Phase::Reading)
}

/// Build the `part/number` decision card when the ordering page prints an
/// ordering scheme rather than the full concatenated order code.
fn scheme_number_decision(state: &State, scheme_page: u32) -> Decision {
    let canonical = normalize_hyphens(crate::part_number(&state.part));
    let note_prefix = if state.note.is_empty() {
        String::new()
    } else {
        format!("{} ", state.note)
    };
    Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "{note_prefix}\"{}\" is not printed verbatim on page {scheme_page}, which shows an ordering scheme. Submit `scheme.segments` (each segment `text` + verbatim `quote` from page {scheme_page}) to verify the composed order code.",
            state.part
        )),
        candidates: vec![Candidate {
            value: canonical.clone(),
            title: crate::pins::cut(format!(
                "{canonical} (compose from ordering scheme on page {scheme_page} with cited segments)"
            )),
            evidence: vec![on_page(
                state,
                scheme_page,
                ORDERING_SCHEME_LOCATION,
                "ordering scheme",
            )],
        }],
        answer: None,
        status: Status::Person,
    }
}

/// How strongly a printed match on a page establishes MPN identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchStatus {
    /// Confirmed by an explicit positive part-number label or ordering-table
    /// identity column (or an unflagged alphanumeric MPN outside non-identity
    /// table columns).
    Verified = 4,
    /// Matched in a non-identity column of an ordering table (e.g. `Marking`,
    /// `Top Side Marking`, `Package`, `Base qty`, `Flash`).
    NonIdentityColumn = 3,
    /// Matched directly under a non-MPN metadata label (e.g. `Document number`,
    /// `Table`, `Revision`).
    NonMpnLabel = 2,
    /// Purely numeric match with no identity label or ordering-table identity
    /// column (e.g. pin diagram labels `5 6 7 8`, page number `44`).
    UnlabelledNumeric = 1,
}

/// The best rank `page` of `text` prints one of `decision`'s numbers at:
/// its runs with a digit, as [`number_decision`] holds a part number has
/// (the maker's name, printed on the title page, is no hit). Respects line
/// and multi-space/tab cell boundaries, disqualifies non-MPN metadata fields
/// (`Document number`, `Table`, `Revision`) and non-identity ordering-table
/// columns (`Marking`, `Package`, `Qty`), and gates pure-numeric candidates
/// on explicit identity context so unrelated bitfields/pin rows never match.
fn page_rank(text: &str, page: u32, decision: &Decision, rows: &str) -> Option<u32> {
    let pages = pages_of(text);
    let page_tok = pages.iter().find(|p| p.page == page)?;
    let page_has_ordering_ctx = page_has_ordering_heading_extended(&page_tok.words)
        || page_tok.lines.iter().any(|l| l.schema.is_some());
    let page_has_base_suffix = page_has_base_suffix_header_lines(&page_tok.lines);
    let mut best = None;
    for candidate in decision.candidates.iter().filter(|c| has_digit(&c.value)) {
        let run: Vec<String> = candidate.value.split_whitespace().map(word).collect();
        let pure_numeric = !has_letter(&candidate.value);
        for line in &page_tok.lines {
            let is_spec_table_row = !is_prose_header_line(&line.words)
                && line.words.len() >= 2
                && line.words.iter().any(|w| has_digit(w));
            let mut offset = 0usize;
            for cell in &line.cells {
                let span = printed_span_in_cell(cell, &run).or_else(|| {
                    if page_has_ordering_ctx || line.schema.is_some() || is_spec_table_row {
                        slash_shorthand_span_in_cell(cell, &run)
                    } else {
                        None
                    }
                });
                if let Some((at, end)) = span {
                    let abs_at = offset + at;
                    let abs_end = offset + end;
                    let label = label_before(&line.words, abs_at);
                    if label == LabelKind::NonMpnMetadata {
                        offset += cell.len();
                        continue;
                    }
                    let row_match = line
                        .schema
                        .as_ref()
                        .map(|s| classify_in_ordering_row(line, s, abs_at, abs_end));
                    let in_id_col = matches!(row_match, Some(RowColumnMatch::Identity { .. }));
                    if matches!(
                        row_match,
                        Some(RowColumnMatch::Marking { .. } | RowColumnMatch::OtherNonIdentity)
                    ) {
                        offset += cell.len();
                        continue;
                    }
                    if pure_numeric && label != LabelKind::PositiveIdentity && !in_id_col {
                        offset += cell.len();
                        continue;
                    }
                    let score = if in_id_col
                        || (!rows.is_empty() && shape(&line.words) == rows)
                        || label == LabelKind::PositiveIdentity
                    {
                        2
                    } else {
                        let before = abs_at.checked_sub(1).and_then(|k| line.words.get(k));
                        let after = line.words.get(abs_end);
                        let value = |w: Option<&String>| w.is_some_and(|w| class(w) != 'w');
                        u32::from(value(before) || value(after))
                    };
                    best = best.max(Some(score));
                }
                offset += cell.len();
            }
            if page_has_base_suffix
                && let Some((abs_at, _abs_end)) = base_suffix_row_span(line, &run)
            {
                let row_match = line
                    .schema
                    .as_ref()
                    .map(|s| classify_in_ordering_row(line, s, abs_at, abs_at + 1));
                if !matches!(
                    row_match,
                    Some(RowColumnMatch::Marking { .. } | RowColumnMatch::OtherNonIdentity)
                ) {
                    best = best.max(Some(2));
                }
            }
        }
    }
    best
}

/// The pages read for the names: the title page and the ordering table.
fn name_pages(state: &State) -> String {
    let ordering = number_page(state);
    if ordering == 1 {
        "1".into()
    } else {
        format!("1, {ordering}")
    }
}

/// Whether `s` contains at least one ASCII digit.
fn has_digit(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_digit())
}

/// Whether `s` contains at least one alphabetic character.
fn has_letter(s: &str) -> bool {
    s.chars().any(char::is_alphabetic)
}

fn is_trailing_footnote_mark(c: char) -> bool {
    matches!(
        c,
        '*' | '†'
            | '‡'
            | '§'
            | '\u{2217}'
            | '⁰'
            | '¹'
            | '²'
            | '³'
            | '⁴'
            | '⁵'
            | '⁶'
            | '⁷'
            | '⁸'
            | '⁹'
    )
}

/// Trim surrounding punctuation/quotes (including full-width CJK punctuation),
/// trailing footnote marks (`*`, `†`, `‡`, `§`, `∗`, superscript digits `¹`..`⁹`),
/// and trailing numeric footnote chains like `(1)(2)(3)` (when the prefix has
/// at least 4 chars with both letter and digit, leaving `(TU)` in `EL817S1(TU)`
/// intact) from one token while preserving its printed letter casing and
/// normalizing Unicode hyphen/dash variants to ASCII `-`.
fn word_preserve_case(token: &str) -> String {
    fn trim_outer(s: &str) -> &str {
        s.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';'
                    | ':'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '.'
                    | '®'
                    | '™'
                    | '"'
                    | '\''
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{201C}'
                    | '\u{201D}'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '，'
                    | '；'
                    | '：'
            )
        })
        .trim_end_matches(|c: char| {
            is_trailing_footnote_mark(c)
                || matches!(
                    c,
                    ',' | ';'
                        | ':'
                        | ')'
                        | ']'
                        | '.'
                        | '®'
                        | '™'
                        | '"'
                        | '\''
                        | '\u{2019}'
                        | '\u{201D}'
                        | '）'
                        | '】'
                        | '，'
                        | '；'
                        | '：'
                )
        })
    }
    let trimmed = trim_outer(token);
    let stripped = strip_trailing_header_footnotes(trimmed);
    let final_str = if stripped.len() < trimmed.len()
        && stripped.len() >= 4
        && has_letter(stripped)
        && has_digit(stripped)
    {
        trim_outer(stripped)
    } else {
        trimmed
    };
    normalize_hyphens(final_str)
}

/// A word as a page or a name has it, for comparing: no punctuation at
/// its ends, any case.
fn word(token: &str) -> String {
    word_preserve_case(token).to_lowercase()
}

/// Whether `s` is non-empty and consists solely of ASCII digits.
fn is_pure_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// One tokenized line split into layout cells at tabs (`\t`) or runs of 2+
/// consecutive spaces (`  `), preserving lowercased tokens, original-case
/// tokens, parenthetical flags, and per-word layout cell indices. Splits
/// inline `:` / `：` (excluding URLs like `http://`) and full-width brackets
/// (`（`, `）`, `【`, `】`) into separate tokens.
fn split_line_tokens(line: &str) -> Option<PageLine> {
    let mut cells: Vec<Vec<String>> = Vec::new();
    let mut current_cell: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut orig_words: Vec<String> = Vec::new();
    let mut paren_tokens: Vec<bool> = Vec::new();
    let mut word_cell: Vec<usize> = Vec::new();
    let mut token = String::new();
    let mut token_in_paren = false;
    let mut paren_depth = 0usize;
    let mut spaces = 0usize;

    let flush_token = |token: &mut String,
                       token_in_paren: &mut bool,
                       cells_len: usize,
                       current_cell: &mut Vec<String>,
                       words: &mut Vec<String>,
                       orig_words: &mut Vec<String>,
                       paren_tokens: &mut Vec<bool>,
                       word_cell: &mut Vec<usize>| {
        if !token.is_empty() {
            let orig = word_preserve_case(token);
            let low = orig.to_lowercase();
            let in_p = *token_in_paren;
            token.clear();
            *token_in_paren = false;
            if !low.is_empty() {
                current_cell.push(low.clone());
                words.push(low);
                orig_words.push(orig);
                paren_tokens.push(in_p);
                word_cell.push(cells_len);
            }
        }
    };
    let flush_cell = |current_cell: &mut Vec<String>, cells: &mut Vec<Vec<String>>| {
        if !current_cell.is_empty() {
            cells.push(core::mem::take(current_cell));
        }
    };

    for (byte_idx, ch) in line.char_indices() {
        if ch == '\t' {
            flush_token(
                &mut token,
                &mut token_in_paren,
                cells.len(),
                &mut current_cell,
                &mut words,
                &mut orig_words,
                &mut paren_tokens,
                &mut word_cell,
            );
            flush_cell(&mut current_cell, &mut cells);
            spaces = 0;
        } else if ch.is_whitespace() {
            flush_token(
                &mut token,
                &mut token_in_paren,
                cells.len(),
                &mut current_cell,
                &mut words,
                &mut orig_words,
                &mut paren_tokens,
                &mut word_cell,
            );
            spaces = spaces.saturating_add(1);
            if spaces >= 2 {
                flush_cell(&mut current_cell, &mut cells);
            }
        } else if matches!(ch, '（' | '）' | '【' | '】') {
            spaces = 0;
            flush_token(
                &mut token,
                &mut token_in_paren,
                cells.len(),
                &mut current_cell,
                &mut words,
                &mut orig_words,
                &mut paren_tokens,
                &mut word_cell,
            );
            if matches!(ch, '（' | '【') {
                paren_depth = paren_depth.saturating_add(1);
            } else {
                paren_depth = paren_depth.saturating_sub(1);
            }
        } else if matches!(ch, ':' | '：') && !(ch == ':' && line[byte_idx + 1..].starts_with("//"))
        {
            spaces = 0;
            flush_token(
                &mut token,
                &mut token_in_paren,
                cells.len(),
                &mut current_cell,
                &mut words,
                &mut orig_words,
                &mut paren_tokens,
                &mut word_cell,
            );
        } else {
            spaces = 0;
            if ch == '(' {
                paren_depth = paren_depth.saturating_add(1);
            }
            if paren_depth > 0 {
                token_in_paren = true;
            }
            token.push(ch);
            if ch == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            }
        }
    }
    flush_token(
        &mut token,
        &mut token_in_paren,
        cells.len(),
        &mut current_cell,
        &mut words,
        &mut orig_words,
        &mut paren_tokens,
        &mut word_cell,
    );
    flush_cell(&mut current_cell, &mut cells);
    if cells.is_empty() {
        return None;
    }
    Some(PageLine {
        raw: line.to_string(),
        words,
        orig_words,
        paren_tokens,
        word_cell,
        cells,
        schema: None,
        carried_package: (None, None),
        is_first_table_row: false,
    })
}

/// One line of extracted page text: its raw text, full word sequence,
/// original-case words, parenthetical token flags, layout cells split on
/// tabs / 2+ spaces, the active ordering-table column schema (if this line
/// is a data row inside a detected ordering table), any rowspanned/wrapped
/// package context carried from an immediately preceding package banner line,
/// and whether this line is the first non-header row after an ordering header.
struct PageLine {
    raw: String,
    words: Vec<String>,
    orig_words: Vec<String>,
    paren_tokens: Vec<bool>,
    word_cell: Vec<usize>,
    cells: Vec<Vec<String>>,
    schema: Option<OrderingSchema>,
    carried_package: (Option<&'static str>, Option<u32>),
    is_first_table_row: bool,
}

/// Parsed tokens of one page: flattened words (for non-numeric multi-word
/// names/quotes) and line/cell-scoped token lists with column-level ordering
/// table schemas.
struct PageTokens {
    page: u32,
    words: Vec<String>,
    lines: Vec<PageLine>,
}

/// The words, lines, layout cells, and ordering-table column schemas of each
/// page of `text`, as the document-text entry marks pages (`=== page N ===`).
fn pages_of(text: &str) -> Vec<PageTokens> {
    let mut pages: Vec<PageTokens> = Vec::new();
    for line in text.lines() {
        if let Some(number) = line
            .trim()
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok())
        {
            pages.push(PageTokens {
                page: number,
                words: Vec::new(),
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(cur) = pages.last_mut()
            && let Some(parsed) = split_line_tokens(line)
        {
            cur.words.extend(parsed.words.iter().cloned());
            cur.lines.push(parsed);
        }
    }
    for p in &mut pages {
        let mut active: Option<OrderingSchema> = None;
        let mut carried: (Option<&'static str>, Option<u32>) = (None, None);
        let mut first_row_idx: Option<usize> = None;
        let mut idx = 0usize;
        while idx < p.lines.len() {
            if let Some((schema, header_end)) = parse_ordering_header_at(&p.lines, idx) {
                active = Some(schema);
                carried = (None, None);
                first_row_idx = Some(header_end + 1);
                idx = header_end + 1;
                continue;
            }
            if active.is_some() && ends_ordering_table(&p.lines[idx]) {
                active = None;
                carried = (None, None);
                first_row_idx = None;
                idx += 1;
                continue;
            }
            if let Some(schema) = &active {
                if let Some(next_carried) = line_carried_package_update(&p.lines[idx], schema) {
                    carried = next_carried;
                }
                p.lines[idx].schema = Some(schema.clone());
                p.lines[idx].carried_package = carried;
                p.lines[idx].is_first_table_row = first_row_idx == Some(idx);
            }
            idx += 1;
        }
    }
    pages
}

/// Whole contiguous numeric identifier boundary check inside one cell:
/// rejects matches immediately preceded or followed by another pure-digit
/// group in the same cell (preventing prefix/suffix/interior matches such as
/// `273141185`, `0273141`, `273141`, or `273` inside `0 273 141 185`).
fn numeric_boundaries_ok(cell: &[String], start: usize, end: usize) -> bool {
    let left_ok = start == 0 || !is_pure_digits(&cell[start - 1]);
    let right_ok = end == cell.len() || !is_pure_digits(&cell[end]);
    left_ok && right_ok
}

/// Expand a suffix-slash shorthand order code printed in an ordering table
/// (e.g. `LM311D/DT` -> `["lm311d", "lm311dt"]`,
/// `MMBZ5242BLT1G/T3G` -> `["mmbz5242blt1g", "mmbz5242blt3g"]`,
/// `ESD5Z3.3T1G/T5G` -> `["esd5z3.3t1g", "esd5z3.3t5g"]`).
/// Returns empty when `token` is not a genuine code slash-shorthand.
fn expand_slash_shorthand(token: &str) -> Vec<String> {
    if !token.contains('/') || token.starts_with('/') || token.ends_with('/') {
        return Vec::new();
    }
    let parts: Vec<&str> = token.split('/').collect();
    if !(2..=6).contains(&parts.len()) || parts.iter().any(|p| p.is_empty()) {
        return Vec::new();
    }
    let base = parts[0];
    if base.len() < 4
        || !has_letter(base)
        || !has_digit(base)
        || is_density_token(base)
        || package_family(base).is_some()
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        return Vec::new();
    }
    let mut out = vec![base.to_ascii_lowercase()];
    let base_low = base.to_ascii_lowercase();
    let char_class = |b: u8| -> u8 {
        if b.is_ascii_digit() {
            1
        } else if b.is_ascii_alphabetic() {
            2
        } else {
            3
        }
    };
    for &alt in &parts[1..] {
        let alt_low = alt.to_ascii_lowercase();
        if alt_low.is_empty()
            || alt_low.len() > base_low.len() + 4
            || !alt_low
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
            || is_packing_token(&alt_low)
            || matches!(
                alt_low.as_str(),
                "rohs" | "green" | "pb-free" | "rail" | "pcs" | "na" | "n"
            )
        {
            continue;
        }
        // Full sibling code after `/` sharing >= 3 leading chars with `base`.
        let shared_lead = base_low
            .bytes()
            .zip(alt_low.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if alt_low.len() >= 4 && has_digit(&alt_low) && has_letter(&alt_low) && shared_lead >= 3 {
            if !out.contains(&alt_low) {
                out.push(alt_low);
            }
            continue;
        }
        // Same-length tail replacement with matching char-class pattern (e.g.
        // `MMBZ5242BLT1G/T3G`, `ESD5Z3.3T1G/T5G`, `BC847A/B/C`).
        let mut expanded: Option<String> = None;
        if alt_low.len() < base_low.len() {
            let split_at = base_low.len() - alt_low.len();
            let tail = &base_low[split_at..];
            let classes_match = tail
                .bytes()
                .zip(alt_low.bytes())
                .all(|(a, b)| char_class(a) == char_class(b));
            if classes_match {
                expanded = Some(format!("{}{}", &base_low[..split_at], alt_low));
            }
        }
        // Prefix-aligned suffix replacement (e.g. `LM311D/DT` -> `LM311DT`,
        // `SN74HC595D/DR` -> `SN74HC595DR`, `MMBZ5242BLT1G/T10G` -> `MMBZ5242BLT10G`).
        if expanded.is_none() {
            let max_k = alt_low.len().min(base_low.len().saturating_sub(2));
            for k in (1..=max_k).rev() {
                if base_low.ends_with(&alt_low[..k]) {
                    let prefix = &base_low[..base_low.len() - k];
                    expanded = Some(format!("{prefix}{alt_low}"));
                    break;
                }
            }
        }
        if expanded.is_none()
            && let Some(first_b) = alt_low.as_bytes().first().copied()
        {
            let window_start = base_low.len().saturating_sub(alt_low.len() + 2);
            if let Some(rel) = base_low[window_start..].rfind(first_b as char) {
                let split_at = window_start + rel;
                if split_at >= 3 {
                    expanded = Some(format!("{}{}", &base_low[..split_at], alt_low));
                }
            }
        }
        // Optional appended letter suffix when `base` ends with an ASCII digit
        // and `alt` is 1..=2 ASCII letters (e.g. `B240/A` -> `["b240", "b240a"]`).
        if expanded.is_none()
            && base_low.as_bytes().last().is_some_and(u8::is_ascii_digit)
            && (1..=2).contains(&alt_low.len())
            && alt_low.bytes().all(|b| b.is_ascii_alphabetic())
        {
            expanded = Some(format!("{base_low}{alt_low}"));
        }
        if let Some(code) = expanded
            && !out.contains(&code)
        {
            out.push(code);
        }
    }
    out
}

/// Where `words` stand inside one layout `cell`, returning the half-open token
/// range `(start, end)`. Enforces whole contiguous numeric identifier
/// boundaries on BOTH exact and compact space-grouped matches, preserving
/// leading zeros and never matching partial prefixes, suffixes, or interiors.
fn printed_span_in_cell(cell: &[String], words: &[String]) -> Option<(usize, usize)> {
    if words.is_empty() {
        return None;
    }
    let pure_numeric_query = words.iter().all(|w| is_pure_digits(w));
    // 1. Exact contiguous token window match.
    for at in 0..=cell.len().saturating_sub(words.len()) {
        if cell.get(at..at + words.len()) == Some(words)
            && (!pure_numeric_query || numeric_boundaries_ok(cell, at, at + words.len()))
        {
            return Some((at, at + words.len()));
        }
    }
    // 2. Space-grouped compact match for digit-bearing identifiers:
    //    - Pure-digit runs of arbitrary group count (e.g. "0273141185" <-> ["0", "273", "141", "185"])
    //    - Alphanumeric stem + single adjacent suffix token (at most 2 tokens,
    //      e.g. "LIS2DW12TR" <-> ["lis2dw12", "tr"]), never joining 3+ separate
    //      ordering-scheme breakdown tokens like "STM32 F 072 C B T 6".
    if !words.iter().any(|w| has_digit(w)) {
        return None;
    }
    let compact: String = words.iter().map(String::as_str).collect();
    if compact.is_empty() {
        return None;
    }
    for start in 0..cell.len() {
        let mut joined = String::new();
        let mut any_digit = false;
        let mut all_pure_digits = true;
        for (offset, tok) in cell[start..].iter().enumerate() {
            if tok.is_empty()
                || !tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                break;
            }
            if !is_pure_digits(tok) {
                all_pure_digits = false;
            }
            if !all_pure_digits && offset >= 2 {
                break;
            }
            if has_digit(tok) {
                any_digit = true;
            }
            joined.push_str(tok);
            if joined.len() == compact.len() {
                let end = start + offset + 1;
                if any_digit && joined == compact && numeric_boundaries_ok(cell, start, end) {
                    return Some((start, end));
                }
                break;
            }
            if joined.len() > compact.len() || !compact.starts_with(joined.as_str()) {
                break;
            }
        }
    }
    None
}

/// Match a single alphanumeric order code via suffix-slash shorthand inside
/// `cell` (e.g. `LM311DT` in `LM311D/DT`, `MMBZ5242BLT3G` in `MMBZ5242BLT1G/T3G`).
fn slash_shorthand_span_in_cell(cell: &[String], words: &[String]) -> Option<(usize, usize)> {
    if words.len() != 1 || !has_digit(&words[0]) || !has_letter(&words[0]) {
        return None;
    }
    let target = words[0].as_str();
    for (idx, tok) in cell.iter().enumerate() {
        if tok.contains('/') && expand_slash_shorthand(tok).iter().any(|e| e == target) {
            return Some((idx, idx + 1));
        }
    }
    None
}

/// On a page with an explicit `"base part number"` / `"base p/n"` + `"suffix"`
/// header, match a single alphanumeric order code formed by joining a base code
/// token + 1..=3 adjacent hyphen-prefixed suffix tokens left-to-right on that
/// exact ordering row (e.g. `PSM712  -LF  -T7` -> `PSM712-LF-T7`).
fn base_suffix_row_span(line: &PageLine, words: &[String]) -> Option<(usize, usize)> {
    if words.len() != 1 || !has_digit(&words[0]) || !has_letter(&words[0]) {
        return None;
    }
    let target = words[0].as_str();
    for start in 0..line.words.len() {
        let base = &line.words[start];
        if base.len() < 3
            || base.starts_with('-')
            || !has_letter(base)
            || !has_digit(base)
            || !target.starts_with(base.as_str())
            || base.len() >= target.len()
        {
            continue;
        }
        let mut joined = base.clone();
        for k in 1..=3 {
            let Some(suf) = line.words.get(start + k) else {
                break;
            };
            if !suf.starts_with('-')
                || suf.len() < 2
                || !suf[1..]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                break;
            }
            joined.push_str(suf);
            if joined == target {
                return Some((start, start + k + 1));
            }
            if joined.len() >= target.len() || !target.starts_with(joined.as_str()) {
                break;
            }
        }
    }
    None
}

/// Whether `words` stand on `page` one after another (exact contiguous words).
fn printed_on(page: &[String], words: &[String]) -> bool {
    !words.is_empty() && page.windows(words.len()).any(|w| w == words)
}

/// One matched run from `state.part` on a page, with its exact printed quote,
/// identity verification status, whether an explicit positive identity label
/// or ordering-table identity column backed it, and any orderable part numbers
/// resolved from a matched chip marking row (`(orderable_mpn, marking_quote)`).
struct MatchedRun {
    value: String,
    page: u32,
    quote: String,
    status: MatchStatus,
    explicit_label: bool,
    identity_packages: Vec<(Option<&'static str>, Option<u32>)>,
    resolved_from_marking: Vec<MarkingResolution>,
    standalone_heading_quote: Option<String>,
}

/// Matched runs of `name`'s words with the best matching page, exact
/// space-joined printed tokens, and column-aware identity classification.
/// Digit-bearing runs match strictly inside a single line/cell with whole
/// numeric identifier boundaries; non-MPN labels (`Document number`, `Table`,
/// `Revision`) and non-identity ordering-table columns (`Marking`, `Package`,
/// `Base qty`, `Flash`) disqualify auto-verification, and pure-numeric runs
/// require positive identity context (`Part Number`, `SPN`, ordering-table
/// identity column). When a match falls in a `Marking` column of an ordering
/// table, the corresponding orderable part number(s) from the same row(s) are
/// collected for explicit human review.
struct BestMatch {
    page: u32,
    quote: String,
    status: MatchStatus,
    explicit: bool,
    identity_packages: Vec<(Option<&'static str>, Option<u32>)>,
    resolved: Vec<MarkingResolution>,
    standalone_heading_quote: Option<String>,
}

fn printed_runs_quoted(name: &[&str], pages: &[PageTokens], on: &[u32]) -> Vec<MatchedRun> {
    let words: Vec<String> = name.iter().map(|w| word(w)).collect();
    let mut runs: Vec<(usize, usize, BestMatch)> = Vec::new();
    for length in (1..=words.len()).rev() {
        for from in 0..=words.len() - length {
            let to = from + length;
            if runs.iter().any(|(a, b, _)| *a <= from && to <= *b) {
                continue;
            }
            let slice = &words[from..to];
            let has_any_digit = slice.iter().any(|w| has_digit(w));
            let has_any_letter = slice.iter().any(|w| has_letter(w));
            let mut best: Option<BestMatch> = None;
            for p in pages
                .iter()
                .filter(|p| on.is_empty() || on.contains(&p.page))
            {
                if has_any_digit {
                    let page_has_ordering_ctx = page_has_ordering_heading_extended(&p.words)
                        || p.lines.iter().any(|l| l.schema.is_some());
                    let page_has_base_suffix = page_has_base_suffix_header_lines(&p.lines);
                    let mut page_best: Option<(String, MatchStatus, bool)> = None;
                    let mut saw_verified_identity = false;
                    let mut saw_non_identity_col = false;
                    let mut non_id_quote: Option<String> = None;
                    let mut standalone_heading_quote: Option<String> = None;
                    let mut identity_packages: Vec<(Option<&'static str>, Option<u32>)> =
                        Vec::new();
                    let mut resolved: Vec<MarkingResolution> = Vec::new();
                    for line in &p.lines {
                        let is_spec_table_row = !is_prose_header_line(&line.words)
                            && line.words.len() >= 2
                            && line.words.iter().any(|w| has_digit(w));
                        let mut offset = 0usize;
                        for cell in &line.cells {
                            let span = printed_span_in_cell(cell, slice).or_else(|| {
                                if page_has_ordering_ctx
                                    || line.schema.is_some()
                                    || is_spec_table_row
                                {
                                    slash_shorthand_span_in_cell(cell, slice)
                                } else {
                                    None
                                }
                            });
                            if let Some((s, e)) = span {
                                let abs_start = offset + s;
                                let abs_end = offset + e;
                                let orig_quote = line
                                    .orig_words
                                    .get(abs_start..abs_end)
                                    .map(|ws| ws.join(" "))
                                    .unwrap_or_else(|| cell[s..e].join(" "));
                                let label = label_before(&line.words, abs_start);
                                let row_match = line.schema.as_ref().map(|sch| {
                                    classify_in_ordering_row(line, sch, abs_start, abs_end)
                                });
                                let (status, explicit) = match row_match {
                                    Some(RowColumnMatch::Identity {
                                        row_package,
                                        row_pins,
                                    }) => {
                                        saw_verified_identity = true;
                                        if (row_package.is_some() || row_pins.is_some())
                                            && !identity_packages.contains(&(row_package, row_pins))
                                        {
                                            identity_packages.push((row_package, row_pins));
                                        }
                                        (MatchStatus::Verified, true)
                                    }
                                    Some(RowColumnMatch::Marking {
                                        orderable,
                                        row_package,
                                        row_pins,
                                        obsolete,
                                    }) => {
                                        saw_non_identity_col = true;
                                        if non_id_quote.is_none() {
                                            non_id_quote = Some(orig_quote.clone());
                                        }
                                        // Collect up to 64 rows so package-matched candidates
                                        // later in the table are never truncated away by earlier
                                        // conflicting-package rows before filtering.
                                        if let Some(mpn) = orderable
                                            && resolved.len() < 64
                                            && !resolved
                                                .iter()
                                                .any(|r| r.orderable.eq_ignore_ascii_case(&mpn))
                                        {
                                            resolved.push(MarkingResolution {
                                                orderable: mpn,
                                                marking: orig_quote.clone(),
                                                row_package,
                                                row_pins,
                                                obsolete,
                                            });
                                        }
                                        (MatchStatus::NonIdentityColumn, false)
                                    }
                                    Some(RowColumnMatch::OtherNonIdentity) => {
                                        saw_non_identity_col = true;
                                        if non_id_quote.is_none() {
                                            non_id_quote = Some(orig_quote.clone());
                                        }
                                        (MatchStatus::NonIdentityColumn, false)
                                    }
                                    None => match label {
                                        LabelKind::PositiveIdentity => {
                                            saw_verified_identity = true;
                                            (MatchStatus::Verified, true)
                                        }
                                        LabelKind::NonMpnMetadata => {
                                            (MatchStatus::NonMpnLabel, false)
                                        }
                                        LabelKind::None => {
                                            if has_any_letter {
                                                // Track standalone title/heading hits outside
                                                // tables (excluding `=` legend lines and package
                                                // names) so a non-identity table hit never
                                                // erases the requested code as a review candidate.
                                                if standalone_heading_quote.is_none()
                                                    && !line.raw.contains('=')
                                                    && package_family(&orig_quote).is_none()
                                                    && !is_density_token(&orig_quote)
                                                    && line.words.len() <= 8
                                                {
                                                    standalone_heading_quote =
                                                        Some(orig_quote.clone());
                                                }
                                                (MatchStatus::Verified, false)
                                            } else {
                                                (MatchStatus::UnlabelledNumeric, false)
                                            }
                                        }
                                    },
                                };
                                let better = page_best
                                    .as_ref()
                                    .is_none_or(|(_, bs, be)| (status, explicit) > (*bs, *be));
                                if better {
                                    page_best = Some((orig_quote, status, explicit));
                                }
                            }
                            offset += cell.len();
                        }
                        if page_has_base_suffix
                            && let Some((abs_start, abs_end)) = base_suffix_row_span(line, slice)
                        {
                            let orig_quote = line
                                .orig_words
                                .get(abs_start..abs_end)
                                .map(|ws| ws.join(" "))
                                .unwrap_or_default();
                            let row_match = line.schema.as_ref().map(|sch| {
                                classify_in_ordering_row(line, sch, abs_start, abs_start + 1)
                            });
                            let (status, explicit) = match row_match {
                                Some(RowColumnMatch::Identity {
                                    row_package,
                                    row_pins,
                                }) => {
                                    saw_verified_identity = true;
                                    if (row_package.is_some() || row_pins.is_some())
                                        && !identity_packages.contains(&(row_package, row_pins))
                                    {
                                        identity_packages.push((row_package, row_pins));
                                    }
                                    (MatchStatus::Verified, true)
                                }
                                Some(
                                    RowColumnMatch::Marking { .. }
                                    | RowColumnMatch::OtherNonIdentity,
                                ) => (MatchStatus::NonIdentityColumn, false),
                                None => {
                                    saw_verified_identity = true;
                                    (MatchStatus::Verified, true)
                                }
                            };
                            let better = page_best
                                .as_ref()
                                .is_none_or(|(_, bs, be)| (status, explicit) > (*bs, *be));
                            if better {
                                page_best = Some((orig_quote, status, explicit));
                            }
                        }
                    }
                    if let Some((mut quote, mut status, mut explicit)) = page_best {
                        // If this token sits in a non-identity column of an ordering table
                        // on this page (e.g. `Marking`, `Package`, `Base qty`) and NEVER
                        // appears in an ordering-table `Identity` column or explicit
                        // `Part Number:` field on this page, a stray legend mention
                        // elsewhere on the page (e.g. `SC6 = SOT23-6L`) must not upgrade
                        // it to Verified.
                        if saw_non_identity_col && !saw_verified_identity {
                            status = MatchStatus::NonIdentityColumn;
                            explicit = false;
                            if let Some(q) = non_id_quote {
                                quote = q;
                            }
                        } else {
                            resolved.clear();
                        }
                        let better = best
                            .as_ref()
                            .is_none_or(|b| (status, explicit) > (b.status, b.explicit));
                        if better {
                            best = Some(BestMatch {
                                page: p.page,
                                quote,
                                status,
                                explicit,
                                identity_packages,
                                resolved,
                                standalone_heading_quote,
                            });
                        }
                    }
                } else if let Some(at) = p.words.windows(slice.len()).position(|w| w == slice)
                    && best.is_none()
                {
                    best = Some(BestMatch {
                        page: p.page,
                        quote: p.words[at..at + slice.len()].join(" "),
                        status: MatchStatus::Verified,
                        explicit: false,
                        identity_packages: Vec::new(),
                        resolved: Vec::new(),
                        standalone_heading_quote: None,
                    });
                }
            }
            if let Some(matched) = best {
                runs.push((from, to, matched));
            }
        }
    }
    runs.sort_by_key(|(from, _, _)| *from);
    runs.into_iter()
        .map(|(from, to, m)| MatchedRun {
            value: name[from..to].join(" "),
            page: m.page,
            quote: m.quote,
            status: m.status,
            explicit_label: m.explicit,
            identity_packages: m.identity_packages,
            resolved_from_marking: m.resolved,
            standalone_heading_quote: m.standalone_heading_quote,
        })
        .collect()
}

/// The runs of `name`'s words that a page prints, longest first and none
/// inside another, each with the first page that prints it. Only pages
/// `on` are searched, all when it is empty.
fn printed_runs(name: &[&str], pages: &[PageTokens], on: &[u32]) -> Vec<(String, u32)> {
    printed_runs_quoted(name, pages, on)
        .into_iter()
        .map(|m| (m.value, m.page))
        .collect()
}

fn on_doc_page(doc: &str, page: u32, location: &str, quote: &str) -> Evidence {
    Evidence {
        source: Source::Document,
        reference: doc.into(),
        page,
        location: location.into(),
        quote: quote.into(),
    }
}

fn on_page(state: &State, page: u32, location: &str, quote: &str) -> Evidence {
    on_doc_page(state.pages.ordering_doc(), page, location, quote)
}

/// Part number candidates when the title/ordering page has no searchable text
/// (image-only / scanned PDF): offer the digit-bearing part-number token(s)
/// from `state.part` for explicit visual confirmation rather than silently
/// dropping the Part.
fn visual_number_decision(state: &State, page: u32) -> Decision {
    let words: Vec<&str> = state.part.split_whitespace().collect();
    let mut runs: Vec<String> = Vec::new();
    for token in &words {
        if token.chars().any(|c| c.is_ascii_digit()) && !runs.iter().any(|r| r == token) {
            runs.push((*token).to_string());
        }
    }
    let whole = state.part.trim();
    if !whole.is_empty() && !runs.iter().any(|r| r == whole) {
        runs.push(whole.to_string());
    }
    runs.truncate(MAX_CANDIDATES);
    let location = if state.pages.ordering > 0 {
        "ordering table (image-only, visual review)"
    } else {
        "title page (image-only, visual review)"
    };
    Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "Page {page} has no searchable text. Confirm which words of \"{}\" are the manufacturer's part number visually from the datasheet:",
            state.part
        )),
        candidates: runs
            .into_iter()
            .map(|run| Candidate {
                title: crate::pins::cut(format!("{run} (verify visually on page {page})")),
                evidence: vec![on_page(state, page, location, &run)],
                value: run,
            })
            .collect(),
        answer: None,
        status: Status::Person,
    }
}

/// The part number's decision: each run of the name the ordering table
/// (else the title page) prints, excluding digitless manufacturer-only words
/// whenever `state.part` carries a digit-bearing part/order code. Unlabelled
/// pure-numeric hits, non-MPN metadata fields (`Document number`, `Table`),
/// and unanchored fallback hits are marked review-only so they never
/// auto-settle or auto-recommend.
fn number_decision(state: &State, text: &str, page: u32) -> Decision {
    let name: Vec<&str> = state.part.split_whitespace().collect();
    let pages = pages_of(text);
    let mut runs = printed_runs_quoted(&name, &pages, &[page]);
    if has_digit(&state.part) {
        // A manufacturer heading like "Bosch Sensortec" must never be offered
        // or auto-settled as the MPN when the requested part carries a
        // digit-bearing part/order code (e.g. "0273141185").
        runs.retain(|m| has_digit(&m.value));
    }
    // Prefer identity-verified digit-bearing matches first.
    runs.sort_by_key(|m| (m.status != MatchStatus::Verified, !has_digit(&m.value)));
    runs.truncate(MAX_CANDIDATES);
    let fallback_page = state.number_search == 2;
    let fallback_anchored_table = fallback_page && state.number_best[1] >= 2;
    let fallback_ordering_page = fallback_page
        && pages
            .iter()
            .find(|p| p.page == page)
            .is_some_and(|p| page_has_ordering_heading(&p.words));
    let drafted_pkg = drafted_package_family(state);
    let drafted_pins = (state.terminals > 0).then_some(state.terminals);
    let mut candidates: Vec<Candidate> = Vec::new();
    for m in runs {
        if candidates.len() >= MAX_CANDIDATES {
            break;
        }
        if m.status == MatchStatus::NonIdentityColumn && !m.resolved_from_marking.is_empty() {
            let mut resolved = m.resolved_from_marking;
            let conflicts_draft = |r: &MarkingResolution| {
                package_conflict_detail(state, drafted_pkg, r.row_package, r.row_pins).is_some()
            };
            // Filter out rows whose package family or pin count conflicts with
            // the already-drafted package BEFORE truncating to MAX_CANDIDATES,
            // whenever at least one compatible row exists.
            if (drafted_pkg.is_some() || drafted_pins.is_some())
                && resolved.iter().any(|r| !conflicts_draft(r))
            {
                resolved.retain(|r| !conflicts_draft(r));
            }
            // Prefer package- and pin-compatible, Active rows ahead of
            // conflicting or Obsolete/NRND rows, preserving table order.
            resolved.sort_by_key(|r| (conflicts_draft(r), r.obsolete));
            for item in resolved {
                if candidates.len() >= MAX_CANDIDATES {
                    break;
                }
                if candidates
                    .iter()
                    .any(|c| c.value.eq_ignore_ascii_case(&item.orderable))
                {
                    continue;
                }
                let conflict =
                    package_conflict_detail(state, drafted_pkg, item.row_package, item.row_pins);
                let row_desc = match (item.row_package, item.row_pins) {
                    (Some(p), Some(n)) => format!("{p}-{n}"),
                    (Some(p), None) => p.to_string(),
                    (None, Some(n)) => format!("{n}-pin"),
                    (None, None) => String::new(),
                };
                let pkg_note = if let Some(ref detail) = conflict {
                    format!(", {detail}")
                } else if !row_desc.is_empty() {
                    format!(", {row_desc}")
                } else {
                    String::new()
                };
                let mut evidence = vec![
                    on_page(
                        state,
                        m.page,
                        MARKING_RESOLVED_LOCATION,
                        &format!("{} (marking: {})", item.orderable, item.marking),
                    ),
                    on_page(state, m.page, NON_IDENTITY_COLUMN_LOCATION, &item.marking),
                ];
                if let Some(detail) = conflict {
                    evidence.push(on_page(state, m.page, PACKAGE_MISMATCH_LOCATION, &detail));
                }
                candidates.push(Candidate {
                    title: crate::pins::cut(format!(
                        "{} (orderable part number for marking \"{}\"{pkg_note} on page {} — confirm identity)",
                        item.orderable, item.marking, m.page
                    )),
                    evidence,
                    value: item.orderable,
                });
            }
            // Do not let a table NonIdentityColumn hit erase a standalone
            // title/heading hit of the exact requested code on the same page.
            if let Some(ref heading_quote) = m.standalone_heading_quote
                && candidates.len() < MAX_CANDIDATES
                && !candidates
                    .iter()
                    .any(|c| c.value.eq_ignore_ascii_case(&m.value))
            {
                candidates.push(Candidate {
                    title: crate::pins::cut(format!(
                        "{} (printed as heading \"{heading_quote}\" on page {} — confirm identity)",
                        m.value, m.page
                    )),
                    evidence: vec![on_page(
                        state,
                        m.page,
                        NON_IDENTITY_COLUMN_LOCATION,
                        heading_quote,
                    )],
                    value: m.value.clone(),
                });
            }
            continue;
        }
        let shown = if m.quote.eq_ignore_ascii_case(&m.value) {
            m.value.clone()
        } else {
            m.quote.clone()
        };
        let mut extra_evidence: Vec<Evidence> = Vec::new();
        let (location, title) = match m.status {
            MatchStatus::NonIdentityColumn => (
                NON_IDENTITY_COLUMN_LOCATION,
                format!(
                    "{} (non-order-code column \"{shown}\" on page {} — confirm identity)",
                    m.value, m.page
                ),
            ),
            MatchStatus::NonMpnLabel => (
                NON_MPN_LABEL_LOCATION,
                format!(
                    "{} (non-part-number field \"{shown}\" on page {} — confirm identity)",
                    m.value, m.page
                ),
            ),
            MatchStatus::UnlabelledNumeric => (
                UNLABELLED_NUMERIC_LOCATION,
                format!(
                    "{} (unlabelled digits \"{shown}\" on page {} — confirm identity)",
                    m.value, m.page
                ),
            ),
            MatchStatus::Verified => {
                // Direct MPN package/pin-count verification: when every
                // ordering-table row for this exact MPN states a package or
                // pin count that conflicts with the already-drafted package,
                // never auto-settle and attach structured mismatch evidence.
                let direct_conflict = (!m.identity_packages.is_empty()
                    && m.identity_packages.iter().all(|&(rp, rn)| {
                        package_conflict_detail(state, drafted_pkg, rp, rn).is_some()
                    }))
                .then(|| {
                    m.identity_packages
                        .iter()
                        .find_map(|&(rp, rn)| package_conflict_detail(state, drafted_pkg, rp, rn))
                })
                .flatten();
                let anchored = fallback_anchored_table
                    || m.explicit_label
                    || (fallback_ordering_page && has_letter(&m.value));
                if let Some(detail) = direct_conflict {
                    extra_evidence.push(on_page(state, m.page, "ordering table", &shown));
                    (
                        PACKAGE_MISMATCH_LOCATION,
                        format!(
                            "{} ({detail} on page {} — confirm identity)",
                            m.value, m.page
                        ),
                    )
                } else if fallback_page && !anchored {
                    (
                        FALLBACK_REVIEW_LOCATION,
                        format!(
                            "{} (found on page {} outside ordering table — confirm identity)",
                            m.value, m.page
                        ),
                    )
                } else {
                    let loc = if fallback_page {
                        if m.explicit_label {
                            "part number field"
                        } else {
                            "ordering table"
                        }
                    } else if state.pages.ordering > 0 {
                        "ordering table"
                    } else {
                        "title page"
                    };
                    (loc, format!("{}, as page {} prints it", m.value, m.page))
                }
            }
        };
        let mut evidence = if location == PACKAGE_MISMATCH_LOCATION {
            let detail = m
                .identity_packages
                .iter()
                .find_map(|&(rp, rn)| package_conflict_detail(state, drafted_pkg, rp, rn))
                .unwrap_or_else(|| shown.clone());
            vec![on_page(state, m.page, PACKAGE_MISMATCH_LOCATION, &detail)]
        } else {
            vec![on_page(state, m.page, location, &shown)]
        };
        evidence.extend(extra_evidence);
        candidates.push(Candidate {
            title: crate::pins::cut(title),
            evidence,
            value: m.value,
        });
    }
    // Space-collapsed match against a printed example code on an ordering-scheme
    // page (e.g. `3 6 . 1 1 . 9 . 0 1 2 . 4 0 1 1` for `36.11.9.012.4011`).
    if candidates.is_empty()
        && let Some(raw_page) = page_raw_text(text, page)
        && pages
            .iter()
            .find(|p| p.page == page)
            .is_some_and(|p| page_has_ordering_scheme(p, &raw_page, &state.part))
    {
        let canonical = normalize_hyphens(crate::part_number(&state.part));
        if let Some(printed) = line_contains_spaced_code(&raw_page, &canonical) {
            candidates.push(Candidate {
                title: crate::pins::cut(format!(
                    "{canonical}, as page {page} prints it (\"{printed}\")"
                )),
                evidence: vec![on_page(state, page, "ordering scheme example", &printed)],
                value: canonical,
            });
        }
    }
    Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "Which words of \"{}\" are the manufacturer's part number?",
            state.part
        )),
        candidates,
        answer: None,
        status: Status::Person,
    }
}

/// The manufacturer's decision: each alphabetic run of the rest of the name
/// that the pages read print; the alphabetic rest as typed when they print
/// none of it. Pure-digit order codes are never recommended as manufacturers.
fn maker_decision_on_doc(state: &State, text: &str, doc: &str) -> Decision {
    let consumed = if state.mpn_source.is_empty() {
        state.mpn.as_str()
    } else {
        state.mpn_source.as_str()
    };
    let rest = rest_of(&state.part, consumed);
    let pages = pages_of(text);
    let mut candidates: Vec<Candidate> = printed_runs(&rest, &pages, &[])
        .into_iter()
        .filter(|(run, _)| has_letter(run))
        .take(MAX_CANDIDATES)
        .map(|(run, page)| Candidate {
            title: crate::pins::cut(format!("{run}, as page {page} prints it")),
            evidence: vec![on_doc_page(doc, page, "page text", &run)],
            value: run,
        })
        .collect();
    let typed = rest.join(" ");
    if !typed.is_empty() && has_letter(&typed) && !candidates.iter().any(|c| c.value == typed) {
        candidates.push(Candidate {
            title: crate::pins::cut(format!("{typed}, as you typed it")),
            evidence: vec![Evidence {
                source: Source::Person,
                reference: "part".into(),
                page: 0,
                location: "the part's name".into(),
                quote: state.part.clone(),
            }],
            value: typed,
        });
    }
    Decision {
        id: "part/manufacturer".into(),
        kind: KIND_MAKER.into(),
        question: crate::pins::cut(format!("Who makes {}?", state.mpn)),
        candidates,
        answer: None,
        status: Status::Person,
    }
}

fn maker_decision(state: &State, text: &str) -> Decision {
    maker_decision_on_doc(state, text, state.pages.ordering_doc())
}

/// The words of `part` around the part number `mpn`, in order.
fn rest_of<'a>(part: &'a str, mpn: &str) -> Vec<&'a str> {
    let words: Vec<&str> = part.split_whitespace().collect();
    let number: Vec<String> = mpn.split_whitespace().map(word).collect();
    let lower: Vec<String> = words.iter().map(|w| word(w)).collect();
    match (0..words.len().saturating_sub(number.len()) + 1)
        .find(|from| lower.get(*from..from + number.len()) == Some(&number[..]))
    {
        Some(from) => words[..from]
            .iter()
            .chain(&words[from + number.len()..])
            .copied()
            .collect(),
        None => words,
    }
}

/// The model's answer for the maker (`pub-maker-read`): a maker with its
/// page and quote is held to the page; none found asks the person; an
/// answer that does not read goes back while the attempts last.
pub fn maker_modelled(state: &mut State, answers: &[String], said: String) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        #[serde(default)]
        maker: String,
        #[serde(default)]
        page: u32,
        #[serde(default)]
        quote: String,
    }
    let Some(read) = answers.first().and_then(|text| {
        sparksmith_generator_sdk::abi::codec::read::<Read>(
            text.as_bytes(),
            sparksmith_generator_sdk::step::wire::limits::EVENT_BYTES,
        )
        .ok()
    }) else {
        return maker_refused(state, said);
    };
    let name = read.maker.trim();
    // The pages name no maker: the person is asked.
    if name.is_empty() || read.page == 0 {
        return ask(state, "pub-maker-name", Phase::Manufacturer);
    }
    if name.len() > MAX_MAKER || read.quote.trim().is_empty() {
        return maker_refused(
            state,
            format!(
                "give the maker's name as printed (at most {MAX_MAKER} characters), its page and the words on that page that name it, exactly as printed."
            ),
        );
    }
    state.maker.name = name.to_string();
    state.maker.page = read.page;
    state.maker.quote = read.quote.trim().to_string();
    ask(state, "pub-maker-cite", Phase::Manufacturer)
}

/// Why the model's maker is not borne out by the pages read: its page is
/// not one of them, its quote is not printed on it, or the quote does not
/// name the maker. None when it is.
pub fn maker_unborne(state: &State, text: &str) -> Option<String> {
    let maker = &state.maker;
    let pages = pages_of(text);
    let Some(page) = pages.iter().find(|p| p.page == maker.page) else {
        return Some(format!(
            "page {} is not one of the pages read ({}); cite one of them.",
            maker.page,
            name_pages(state)
        ));
    };
    let words = &page.words;
    let quote: Vec<String> = maker
        .quote
        .split_whitespace()
        .map(word)
        .filter(|w| !w.is_empty())
        .collect();
    if !printed_on(words, &quote) {
        return Some(format!(
            "page {} does not print \"{}\"; quote the words that name the maker exactly as that page prints them.",
            maker.page, maker.quote
        ));
    }
    let name: Vec<String> = maker
        .name
        .split_whitespace()
        .map(word)
        .filter(|w| !w.is_empty())
        .collect();
    if !printed_on(&quote, &name) {
        return Some(format!(
            "the quote \"{}\" does not name \"{}\"; give the maker as the quote prints it.",
            maker.quote, maker.name
        ));
    }
    None
}

/// The model's maker held to its page: borne out, it is recorded with its
/// page citation and settled without pausing on a 1-option confirmation;
/// on an image-only page with no searchable text, it is offered for explicit
/// visual confirmation rather than rejected against empty text;
/// else back to the model while the attempts last.
fn maker_cited(state: &mut State, text: &str) -> Vec<Request> {
    if !crate::searchable(text) {
        let maker = state.maker.clone();
        state.flag(
            "part.manufacturer.visual_only",
            None,
            format!(
                "Page {} has no searchable text; verify the manufacturer \"{}\" visually.",
                maker.page, maker.name
            ),
        );
        let mut decision = state
            .asking
            .take()
            .unwrap_or_else(|| maker_decision(state, ""));
        decision.candidates = vec![Candidate {
            title: crate::pins::cut(format!(
                "{} (verify visually on page {})",
                maker.name, maker.page
            )),
            evidence: vec![on_page(
                state,
                maker.page,
                "the maker's name (image-only, visual review)",
                &maker.quote,
            )],
            value: maker.name,
        }];
        return put(state, "pub-maker", Phase::Manufacturer, decision, "");
    }
    if let Some(why) = maker_unborne(state, text) {
        return maker_refused(state, why);
    }
    let maker = state.maker.clone();
    let mut decision = state
        .asking
        .take()
        .unwrap_or_else(|| maker_decision(state, ""));
    decision.candidates = vec![Candidate {
        title: crate::pins::cut(format!("{}, as page {} prints it", maker.name, maker.page)),
        evidence: vec![on_page(state, maker.page, "the maker's name", &maker.quote)],
        value: maker.name,
    }];
    settle_maker(state, decision, "model")
}

/// The model's maker refused (`why`): asked again with the words while the
/// policy's attempts last (`part.manufacturer`), then the person names it
/// on the card.
fn maker_refused(state: &mut State, why: String) -> Vec<Request> {
    let maker = &mut state.maker;
    maker.note = crate::pins::cut(why);
    if maker.attempt < maker.attempts {
        maker.attempt += 1;
        return ask(state, "pub-maker-read", Phase::Manufacturer);
    }
    ask(state, "pub-maker-name", Phase::Manufacturer)
}

/// The person's answer on the maker card: the manufacturer they name is
/// the decision's answer, theirs; keeping the drafts ends the run
/// unpublished, as they chose.
pub fn named_by(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Fields {
        #[serde(default)]
        manufacturer: String,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Named {
        #[serde(default)]
        fields: Fields,
    }
    let by = crate::respondent(actor);
    if action != crate::APPLY {
        state.asking = None;
        return unpublished(
            state,
            &format!(
                "{} kept it as drafts, naming no manufacturer",
                crate::actor_phrase(actor)
            ),
        );
    }
    let named: Named = decode!(state, values, "the respondent's answer");
    let maker = named.fields.manufacturer.trim().to_string();
    // Nothing named, or too long: the card is shown again.
    if maker.is_empty() || maker.len() > MAX_MAKER {
        return ask(state, "pub-maker-name", Phase::Manufacturer);
    }
    let mpn = state.mpn.clone();
    let mut decided = state.asking.take().unwrap_or_else(|| Decision {
        id: "part/manufacturer".into(),
        kind: KIND_MAKER.into(),
        question: crate::pins::cut(format!("Who makes {mpn}?")),
        candidates: Vec::new(),
        answer: None,
        status: Status::Person,
    });
    decided.answer = Some(answer(
        &maker,
        by,
        format!(
            "Named by {}: the name and the pages read name no manufacturer.",
            crate::actor_phrase(actor)
        ),
        vec![verified(by, true, "")],
        Confidence::High,
    ));
    decided.status = Status::Settled;
    state.manufacturer = maker;
    state.mpn = strip_manufacturer_prefix(&state.mpn, &state.manufacturer);
    let mut requests = vec![Request::Record {
        decisions: vec![decided],
    }];
    requests.extend(crate::ratings::start(state));
    requests
}

/// No page looked at printed a verbatim match for the part's name: NEVER
/// abort with 0 Parts unasked; instead open an interactive `part/number`
/// decision (`recommended: ""`) so the author can submit a verified printed
/// order code, `scheme.segments`, or stop.
fn ask_unprinted_number(state: &mut State) -> Vec<Request> {
    let first = number_page(state);
    let pages = if state.number_page > first {
        format!("pages {first} to {}", state.number_page)
    } else {
        format!("page {first}")
    };
    let decision = Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "No verbatim part number for \"{}\" was found on {pages} of {}. Submit a verified printed order code, `scheme.segments` from an ordering scheme, or submit `stop` to keep as drafts unpublished.",
            state.part,
            state.pages.ordering_doc()
        )),
        candidates: Vec::new(),
        answer: None,
        status: Status::Person,
    };
    state.asking = Some(decision);
    ask(state, "pub-number", Phase::PartNumber)
}

/// Keep the engine's exact finding code and affected draft. The message is
/// illustrative only. Multiple pad pairs can share one mask-web finding code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct ReviewFinding {
    pub draft: u64,
    pub code: String,
    pub count: u32,
    pub example: String,
}

/// Maximum distinct grouped finding codes retained in plugin state across the
/// publish set (blocking findings are always retained first).
const MAX_REVIEW_GROUPS: usize = 24;
/// Findings read per indexed `Request::Data` page when even the wildcard
/// `code`+`blocks` scan exceeds the event view cap.
/// 30 findings × 2 pointers (`code`, `blocks`) = 60 ≤ `limits::LIST` (64).
const CHECK_PAGE_SIZE: usize = 30;
/// Representative example messages fetched per `Request::Data` batch.
const EXAMPLE_BATCH_SIZE: usize = 16;

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_u64_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct ScanGroup {
    code: String,
    count: u32,
    first_index: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    blocking: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    example: String,
}

/// Bounded scan over a held `component.check` reply handle when the initial
/// wildcard view was truncated (`cut = true`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct CheckScan {
    origin: String,
    handle: String,
    #[serde(default, skip_serializing_if = "is_false")]
    publishable: bool,
    #[serde(default, skip_serializing_if = "is_u64_zero")]
    draft_id: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    makes: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    with: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blocked: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<ScanGroup>,
    #[serde(default, skip_serializing_if = "is_zero")]
    page_offset: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    page_size: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    example_cursor: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    example_batch: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    overflow_nonblocking: u32,
}

impl CheckScan {
    fn new(origin: &str, handle: String) -> Self {
        Self {
            origin: origin.into(),
            handle,
            publishable: false,
            draft_id: 0,
            makes: String::new(),
            with: Vec::new(),
            blocked: Vec::new(),
            groups: Vec::new(),
            page_offset: 0,
            page_size: CHECK_PAGE_SIZE as u32,
            example_cursor: 0,
            example_batch: EXAMPLE_BATCH_SIZE as u32,
            overflow_nonblocking: 0,
        }
    }

    fn record(&mut self, code: &str, index: u32, blocking: bool) {
        if let Some(group) = self
            .groups
            .iter_mut()
            .find(|g| g.code == code && g.blocking == blocking)
        {
            group.count = group.count.saturating_add(1);
            return;
        }
        if blocking {
            if self.groups.len() >= MAX_REVIEW_GROUPS
                && let Some(pos) = self.groups.iter().rposition(|g| !g.blocking)
            {
                let evicted = self.groups.remove(pos);
                self.overflow_nonblocking = self.overflow_nonblocking.saturating_add(evicted.count);
            }
            self.groups.push(ScanGroup {
                code: code.into(),
                count: 1,
                first_index: index,
                blocking: true,
                example: String::new(),
            });
        } else if self.groups.len() < MAX_REVIEW_GROUPS {
            self.groups.push(ScanGroup {
                code: code.into(),
                count: 1,
                first_index: index,
                blocking: false,
                example: String::new(),
            });
        } else {
            self.overflow_nonblocking = self.overflow_nonblocking.saturating_add(1);
        }
    }
}

pub fn incomplete_check(state: &mut State) -> Vec<Request> {
    state.check_scan = None;
    unpublished(
        state,
        "The complete draft checks could not be read. Inspect the drafts before publishing.",
    )
}

fn push_review_finding(state: &mut State, draft: u64, code: &str, count: u32, example: &str) {
    if count == 0 {
        return;
    }
    if let Some(row) = state
        .review_findings
        .iter_mut()
        .find(|row| row.draft == draft && row.code == code)
    {
        row.count = row.count.saturating_add(count);
        return;
    }
    if state.review_findings.len() < MAX_REVIEW_GROUPS {
        state.review_findings.push(ReviewFinding {
            draft,
            code: code.into(),
            count,
            example: crate::cut_to(example, 160),
        });
    } else if let Some(more) = state
        .review_findings
        .iter_mut()
        .find(|row| row.draft == draft && row.code == "findings.more")
    {
        more.count = more.count.saturating_add(count);
    } else {
        state.review_findings.push(ReviewFinding {
            draft,
            code: "findings.more".into(),
            count,
            example: "Additional non-blocking findings; inspect the draft check report.".into(),
        });
    }
}

fn collect_findings(state: &mut State, checked: &Checked) -> bool {
    if checked.codes.len() != checked.messages.len() {
        return false;
    }
    for (code, message) in checked.codes.iter().zip(&checked.messages) {
        push_review_finding(state, checked.id, code, 1, message);
    }
    true
}

fn merge_scan_groups(state: &mut State, draft: u64, groups: &[ScanGroup], overflow: u32) {
    for group in groups {
        push_review_finding(state, draft, &group.code, group.count, &group.example);
    }
    if overflow > 0 {
        push_review_finding(
            state,
            draft,
            "findings.more",
            overflow,
            "Additional non-blocking findings; inspect the draft check report.",
        );
    }
}

fn format_blocking_groups(groups: &[ScanGroup]) -> String {
    let parts: Vec<String> = groups
        .iter()
        .filter(|g| g.blocking)
        .map(|g| {
            let msg = if g.example.is_empty() {
                g.code.as_str()
            } else {
                g.example.as_str()
            };
            if g.count > 1 {
                format!("{}× {} (e.g. {})", g.count, g.code, msg)
            } else if g.example.is_empty() {
                g.code.clone()
            } else {
                format!("{}: {}", g.code, msg)
            }
        })
        .collect();
    if parts.is_empty() {
        "one or more blocking findings".into()
    } else {
        parts.join("; ")
    }
}

fn start_check_scan(state: &mut State, origin: &str, handle: String) -> Vec<Request> {
    if handle.is_empty() {
        return incomplete_check(state);
    }
    state.check_scan = Some(CheckScan::new(origin, handle));
    ask(state, "pub-check-meta", Phase::Checks)
}

fn begin_examples_or_finish(state: &mut State) -> Vec<Request> {
    let Some(scan) = state.check_scan.as_mut() else {
        return incomplete_check(state);
    };
    scan.groups.sort_by_key(|g| (!g.blocking, g.first_index));
    if scan.groups.is_empty() {
        return finish_check_scan(state);
    }
    scan.example_cursor = 0;
    scan.example_batch = EXAMPLE_BATCH_SIZE as u32;
    ask(state, "pub-check-examples", Phase::Checks)
}

fn finish_check_scan(state: &mut State) -> Vec<Request> {
    let Some(scan) = state.check_scan.take() else {
        return incomplete_check(state);
    };
    match scan.origin.as_str() {
        "pub-check" => {
            state.publish_with = scan.with;
            state.publishing = scan.makes;
            state.blocked = scan.blocked;
            if !state.blocked.is_empty() {
                ask(state, "pub-blocked", Phase::Checks)
            } else if !scan.publishable {
                let why = crate::pins::cut(format!(
                    "its checks block it: {}",
                    format_blocking_groups(&scan.groups)
                ));
                unpublished(state, &why)
            } else if scan.draft_id != state.part_draft {
                incomplete_check(state)
            } else {
                state.review_findings.clear();
                state.review_cursor = 0;
                merge_scan_groups(
                    state,
                    scan.draft_id,
                    &scan.groups,
                    scan.overflow_nonblocking,
                );
                next_check(state)
            }
        }
        "pub-dependency" => {
            if state.publish_with.get(state.review_cursor) != Some(&scan.draft_id) {
                return incomplete_check(state);
            }
            if !scan.publishable {
                let why = crate::pins::cut(format!(
                    "a draft it is published with cannot publish: {}",
                    format_blocking_groups(&scan.groups)
                ));
                return unpublished(state, &why);
            }
            merge_scan_groups(
                state,
                scan.draft_id,
                &scan.groups,
                scan.overflow_nonblocking,
            );
            state.review_cursor += 1;
            next_check(state)
        }
        "pub-blocked" => {
            let why = crate::pins::cut(format!(
                "a draft it is published with cannot publish: {}",
                format_blocking_groups(&scan.groups)
            ));
            unpublished(state, &why)
        }
        _ => incomplete_check(state),
    }
}

fn next_check(state: &mut State) -> Vec<Request> {
    if state.review_cursor < state.publish_with.len() {
        ask(state, "pub-dependency", Phase::Checks)
    } else {
        ask(state, "pub-report", Phase::Review)
    }
}

/// The check permits publication even with nonblocking findings. Never let
/// accepting the recommendation approve those findings for the user.
fn publish_decision(state: &State) -> Decision {
    let preview = Evidence {
        source: Source::Check,
        reference: "component.check".into(),
        page: 0,
        location: "the publish set".into(),
        quote: state.note.clone(),
    };
    let count = publish_set(state).len();
    let noun = if count == 1 {
        "new component revision"
    } else {
        "new component revisions"
    };
    let findings = state
        .review_findings
        .iter()
        .fold(0u32, |n, f| n.saturating_add(f.count));
    let pending = findings as usize + state.review_notes.len();
    let items = if pending == 1 { "item" } else { "items" };
    let mut review = Vec::new();
    let rows = state
        .review_findings
        .iter()
        .map(|f| Evidence {
            source: Source::Check,
            reference: f.code.clone(),
            page: 0,
            location: format!(
                "draft {} ({} {})",
                f.draft,
                f.count,
                if f.count == 1 {
                    "occurrence"
                } else {
                    "occurrences"
                }
            ),
            quote: f.example.clone(),
        })
        .chain(state.review_notes.iter().map(|note| {
            Evidence {
                source: Source::Rule,
                reference: note.code.clone(),
                page: 0,
                location: note
                    .pin
                    .as_ref()
                    .map_or_else(|| "datasheet review".into(), |p| format!("pin {p}")),
                quote: note.message.clone(),
            }
        }));
    let groups = state.review_findings.len() + state.review_notes.len();
    let shown = if groups > crate::limits::EVIDENCE {
        crate::limits::EVIDENCE.saturating_sub(1)
    } else {
        groups
    };
    review.extend(rows.take(shown));
    if groups > shown {
        review.push(Evidence {
            source: Source::Check,
            reference: "review.more".into(),
            page: 0,
            location: "review".into(),
            quote: format!(
                "{} more groups. Review the full list in the drafts and workflow report.",
                groups - shown
            ),
        });
    }
    let publish = Candidate {
        value: PUBLISH.into(),
        title: if pending == 0 {
            format!("Ready to publish {count} {noun}")
        } else {
            format!("Publish {count} {noun} despite the findings")
        },
        evidence: vec![
            preview,
            Evidence {
                source: Source::Check,
                reference: "library.review_check".into(),
                page: 0,
                location: "report validation".into(),
                quote: "accepted".into(),
            },
        ],
    };
    let keep = Candidate {
        value: KEEP.into(),
        title: if pending == 0 {
            "Keep as drafts, unpublished".into()
        } else {
            format!("Keep as drafts and review {pending} outstanding {items}")
        },
        evidence: review,
    };
    let (question, candidates) = if pending == 0 {
        (
            format!(
                "Publish {} by {} to the project's library?",
                state.mpn, state.manufacturer
            ),
            vec![publish, keep],
        )
    } else {
        (
            format!(
                "{} has {pending} outstanding {items}. Keep the drafts or publish to the project's library?",
                state.mpn
            ),
            vec![keep, publish],
        )
    };
    Decision {
        id: "part/publish".into(),
        kind: KIND_PUBLISH.into(),
        question: crate::pins::cut(question),
        candidates,
        answer: None,
        status: Status::Person,
    }
}

/// The drafts one publish lists: the Part's and those it needs.
fn publish_set(state: &State) -> Vec<u64> {
    let mut set = state.publish_with.clone();
    set.push(state.part_draft);
    set
}

/// A published project revision, as the library entries name one.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Root {
    kind: &'static str,
    id: u64,
    revision: u64,
}

/// The published Part, whose closure brings its component and the rest.
fn root(state: &State) -> Root {
    Root {
        kind: "part",
        id: state.published_part[0],
        revision: state.published_part[1],
    }
}

/// The folder card: the person's own library first (made there, on their
/// yes, when it does not exist yet), then every other ready folder that
/// takes writes, then keeping the part in this project only. The person
/// picks; what the write did is added to their choice once it ran.
fn folder_decision(state: &State) -> Decision {
    let listed = |location: &str, quote: &str| Evidence {
        source: Source::Check,
        reference: "library.sources".into(),
        page: 0,
        location: location.into(),
        quote: quote.into(),
    };
    let mut candidates = Vec::new();
    if !state.personal.is_empty() {
        candidates.push(Candidate {
            value: CREATE.into(),
            title: crate::pins::cut(format!(
                "Create {PERSONAL} at {} and publish it there",
                state.personal
            )),
            evidence: vec![listed(&state.personal, "your own library, not made yet")],
        });
    }
    for (k, [_, name]) in state.folders.iter().enumerate() {
        candidates.push(Candidate {
            value: format!("{FOLDER}:{k}"),
            title: crate::pins::cut(format!("Publish it to {name}")),
            evidence: vec![listed(name, "a library folder that takes writes")],
        });
    }
    candidates.push(Candidate {
        value: HERE.into(),
        title: "Keep it in this project only; a run in another project makes it again".into(),
        evidence: vec![listed("this project", "published in this project")],
    });
    Decision {
        id: "part/folder".into(),
        kind: KIND_FOLDER.into(),
        question: crate::pins::cut(format!(
            "Also publish {} to a library folder, so later runs in any project find it?",
            state.mpn
        )),
        candidates,
        answer: None,
        status: Status::Person,
    }
}

/// End made: published in the project, and `folder` says where else. A
/// part found published here already ([`State::reused`](crate::State))
/// ends as found, with where it went.
fn finished(state: &mut State, folder: &str) -> Vec<Request> {
    if state.reused {
        let summary = crate::pins::cut(format!(
            "{} is already in this project; {}.",
            state.mpn,
            folder.trim_start_matches("and ").trim_end_matches('.')
        ));
        let result = crate::text_map(&[("mpn", state.mpn.clone()), ("path", "reused".into())]);
        return end(state, Phase::Done, Outcome::Made, summary, result);
    }
    let published = crate::pins::cut(format!(
        "Published as {} by {} in this project; {}",
        state.mpn,
        state.manufacturer,
        folder.trim_end_matches('.')
    ));
    crate::report(
        state,
        crate::Stage::Publish.name(),
        crate::STATUS_DONE,
        &format!("{published}."),
    );
    // The summary is written as the run ends, with the open count.
    let summary = String::new();
    let (generator, preset) = (state.generator.clone(), state.preset.clone());
    let result = result(state, crate::package_path(state), &generator, &preset);
    end(state, Phase::Done, Outcome::Made, summary, result)
}

/// The request for an open entry of this step.
pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let call = |entry: &str, params: String, want: &[&str], dry_run: bool| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run,
    };
    Some(match what {
        "pub-read" => call(
            "assist.document_text",
            crate::text_map(&[
                ("document", state.pages.ordering_doc().to_string()),
                ("pages", name_pages(state)),
            ]),
            &["/text"],
            false,
        ),
        "pub-more" => call(
            "assist.document_text",
            crate::text_map(&[
                ("document", state.pages.ordering_doc().to_string()),
                ("pages", state.number_page.to_string()),
            ]),
            &["/text"],
            false,
        ),
        "pub-reread" => Request::Data {
            id,
            file: state.name_text.clone(),
            want: vec!["/text".into()],
        },
        "pub-maker-doc" => call(
            "assist.document_text",
            crate::text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", "1".into()),
            ]),
            &["/text"],
            false,
        ),
        "pub-verify-mpn" => {
            if !state.name_text.is_empty() {
                Request::Data {
                    id,
                    file: state.name_text.clone(),
                    want: vec!["/text".into()],
                }
            } else {
                call(
                    "assist.document_text",
                    crate::text_map(&[
                        ("document", state.pages.ordering_doc().to_string()),
                        ("pages", number_page(state).to_string()),
                    ]),
                    &["/text"],
                    false,
                )
            }
        }
        "pub-verify-scheme" => {
            let default_page = if state.ordering_scheme_page > 0 {
                state.ordering_scheme_page
            } else {
                number_page(state)
            };
            let mut needed: Vec<u32> = vec![default_page];
            if let Some(scheme) = &state.pending_scheme {
                for seg in &scheme.segments {
                    if seg.page > 0 && !needed.contains(&seg.page) {
                        needed.push(seg.page);
                    }
                }
            }
            needed.sort_unstable();
            let covered_by_name_text = !state.name_text.is_empty()
                && needed.iter().all(|&p| p == 1 || p == number_page(state));
            if covered_by_name_text {
                Request::Data {
                    id,
                    file: state.name_text.clone(),
                    want: vec!["/text".into()],
                }
            } else {
                let pages_arg = needed
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                call(
                    "assist.document_text",
                    crate::text_map(&[
                        ("document", state.pages.ordering_doc().to_string()),
                        ("pages", pages_arg),
                    ]),
                    &["/text"],
                    false,
                )
            }
        }
        "pub-ordering-early" => {
            let decision = state.asking.clone()?;
            Request::Decide {
                id,
                decision,
                recommended: String::new(),
            }
        }
        "pub-maker-image" => {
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
                    page: 1,
                }),
                &[],
                false,
            )
        }
        "pub-maker-read" => Request::Model {
            id,
            prompt: MAKER_PROMPT.into(),
            values: crate::text_map(&[
                ("attempt", state.maker.attempt.to_string()),
                ("note", state.maker.note.clone()),
                ("part", state.part.clone()),
                ("number", state.mpn.clone()),
                ("pages", name_pages(state)),
            ]),
            context: [state.name_text.clone(), state.maker.image.clone()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
            schema: MAKER_PROMPT.into(),
            tools: Vec::new(),
            samples: 1,
        },
        "pub-maker-cite" => Request::Data {
            id,
            file: state.name_text.clone(),
            want: vec!["/text".into()],
        },
        "pub-maker-name" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Values {
                manufacturer: &'static str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Card {
                title: String,
                summary: String,
                values: Values,
            }
            Request::Item {
                id,
                layout: MAKER_LAYOUT.into(),
                data: json(&Card {
                    title: crate::pins::cut(format!("Who makes {}?", state.mpn)),
                    summary: crate::pins::cut(if state.maker.note.is_empty() {
                        format!(
                            "Neither the part's name nor pages {} of the datasheet name its manufacturer. Name it as the datasheet does, and the part is published with it.",
                            name_pages(state)
                        )
                    } else {
                        format!(
                            "The manufacturer read off pages {} was not borne out by them: {} Name it as the datasheet does, and the part is published with it.",
                            name_pages(state),
                            state.maker.note
                        )
                    }),
                    values: Values { manufacturer: "" },
                }),
                waits: Waits::Once,
                place: PLACE_CHAT.into(),
            }
        }
        "pub-number" | "pub-maker" | "pub-ask" | "pub-folder" => {
            let decision = state.asking.clone()?;
            let recommended = if what == "pub-number"
                && decision.candidates.first().is_some_and(|c| {
                    c.evidence
                        .iter()
                        .any(|e| e.location == PACKAGE_MISMATCH_LOCATION)
                        || c.evidence
                            .iter()
                            .all(|e| is_review_only_location(&e.location))
                }) {
                // Review-only MPN matches (unlabelled numbers, non-MPN metadata
                // fields like Document number / Table, package/pin-count
                // mismatches, unanchored fallback hits, or visual-only pages)
                // must emit NO automatic recommendation.
                String::new()
            } else {
                decision
                    .candidates
                    .first()
                    .map(|c| c.value.clone())
                    .unwrap_or_default()
            };
            Request::Decide {
                id,
                decision,
                recommended,
            }
        }
        "pub-part" => call(
            "library.draft_part",
            crate::ratings::draft_params(state),
            &["/outcome/id"],
            false,
        ),
        "pub-check" | "pub-dependency" | "pub-blocked" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Target {
                target: &'static str,
                id: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Check {
                target: Target,
            }
            let draft = if what == "pub-check" {
                state.part_draft
            } else if what == "pub-dependency" {
                *state.publish_with.get(state.review_cursor)?
            } else {
                state.blocked.first().copied().unwrap_or(state.part_draft)
            };
            call(
                "component.check",
                json(&Check {
                    target: Target {
                        target: "draft",
                        id: draft,
                    },
                }),
                &[
                    "/result/publishable",
                    "/result/publish_with/*/id",
                    "/result/publish_with/*/kind",
                    "/result/publish_with/*/revision",
                    "/result/revision/kind",
                    "/result/revision/id",
                    "/result/revision/revision",
                    "/result/blocked_by/*/id",
                    "/result/findings/*/code",
                    "/result/findings/*/message",
                    "/result/findings/*/blocks",
                ],
                false,
            )
        }
        "pub-check-meta" => {
            let scan = state.check_scan.as_ref()?;
            Request::Data {
                id,
                file: scan.handle.clone(),
                want: vec![
                    "/result/publishable".into(),
                    "/result/publish_with/*/id".into(),
                    "/result/publish_with/*/kind".into(),
                    "/result/publish_with/*/revision".into(),
                    "/result/revision/kind".into(),
                    "/result/revision/id".into(),
                    "/result/revision/revision".into(),
                    "/result/blocked_by/*/id".into(),
                ],
            }
        }
        "pub-check-codes" => {
            let scan = state.check_scan.as_ref()?;
            Request::Data {
                id,
                file: scan.handle.clone(),
                want: vec![
                    "/result/findings/*/code".into(),
                    "/result/findings/*/blocks".into(),
                ],
            }
        }
        "pub-check-page" => {
            let scan = state.check_scan.as_ref()?;
            let size = (scan.page_size as usize).clamp(1, CHECK_PAGE_SIZE);
            let mut want = Vec::with_capacity(size * 2);
            for offset in 0..size {
                let index = scan.page_offset.saturating_add(offset as u32);
                want.push(format!("/result/findings/{index}/code"));
                want.push(format!("/result/findings/{index}/blocks"));
            }
            Request::Data {
                id,
                file: scan.handle.clone(),
                want,
            }
        }
        "pub-check-examples" => {
            let scan = state.check_scan.as_ref()?;
            let start = scan.example_cursor as usize;
            let batch = (scan.example_batch as usize).clamp(1, EXAMPLE_BATCH_SIZE);
            let end = start.saturating_add(batch).min(scan.groups.len());
            let mut want = Vec::with_capacity(end.saturating_sub(start));
            for group in &scan.groups[start..end] {
                want.push(format!("/result/findings/{}/message", group.first_index));
            }
            Request::Data {
                id,
                file: scan.handle.clone(),
                want,
            }
        }
        "pub-report" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Ledger {
                #[serde(rename = "$ref")]
                handle: &'static str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Report<'a> {
                ledger: Ledger,
                part: &'a str,
                summary: &'a str,
            }
            call(
                "assist.review_report",
                json(&Report {
                    ledger: Ledger { handle: LEDGER },
                    part: &state.mpn,
                    summary: &stages_text(state),
                }),
                &[],
                false,
            )
        }
        "pub-review" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Held<'a> {
                #[serde(rename = "$ref")]
                handle: &'a str,
                at: &'static str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Review<'a> {
                component: u64,
                report: Held<'a>,
            }
            call(
                "library.review_check",
                json(&Review {
                    component: state.root_id,
                    report: Held {
                        handle: &state.report,
                        at: "/report",
                    },
                }),
                &["/accepted", "/problems"],
                false,
            )
        }
        "pub-publish" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Publish {
                drafts: Vec<u64>,
            }
            call(
                "library.publish",
                json(&Publish {
                    drafts: publish_set(state),
                }),
                &[
                    "/outcome/revisions/*/kind",
                    "/outcome/revisions/*/id",
                    "/outcome/revisions/*/revision",
                ],
                false,
            )
        }
        // The person's library folders, to offer the part to one that
        // takes writes.
        "pub-sources" => call(
            "library.sources",
            "{}".into(),
            &["/sources", "/personal"],
            false,
        ),
        // The person's own library, on their yes: the host makes it where it
        // keeps it (or adds back the one already there); the run names no
        // path.
        "pub-create" => call(
            "library.source.personal",
            alloc::format!("{{\"name\":{}}}", json(&state.folder[1])),
            &["/created/library"],
            false,
        ),
        // What publishing the Part to that folder would write: the impact
        // preview the app's Promote card shows. The core takes the ids of
        // lineages new to the folder as given; the preview's are numbered
        // placeholders, counted and never written (the publish draws its
        // own).
        "pub-preview" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Params<'a> {
                root: Root,
                library: &'a str,
                name: &'a str,
                fresh: Vec<String>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Preview<'a> {
                query: &'static str,
                params: Params<'a>,
            }
            call(
                "project.query",
                json(&Preview {
                    query: "library.promote_preview",
                    params: Params {
                        root: root(state),
                        library: &state.folder[0],
                        name: &state.folder[1],
                        fresh: (1..=PREVIEW_LINEAGES)
                            .map(|n| alloc::format!("{n:032x}"))
                            .collect(),
                    },
                }),
                &["/result/used", "/result/origins/*/direction"],
                false,
            )
        }
        "pub-folder-write" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Write<'a> {
                root: Root,
                library: &'a str,
            }
            call(
                "library.publish_to_folder",
                json(&Write {
                    root: root(state),
                    library: &state.folder[0],
                }),
                &["/written/records", "/written/unchanged"],
                false,
            )
        }
        _ => return None,
    })
}

/// The host's name of the run's own ledger.
const LEDGER: &str = "ledger:";

/// The part is made and its pins applied: on to its names.
pub fn start(state: &mut State) -> Vec<Request> {
    state.note.clear();
    ask(state, "pub-read", Phase::PartNumber)
}

/// Each stage's outcome as one line, what the review report says the run
/// came to.
fn stages_text(state: &State) -> String {
    state
        .stages
        .iter()
        .map(|s| format!("{} {}: {}", s.stage, s.status, s.reason))
        .collect::<Vec<_>>()
        .join("; ")
}

/// End with the part made and not published, saying why.
fn unpublished(state: &mut State, why: &str) -> Vec<Request> {
    crate::report(
        state,
        crate::Stage::Publish.name(),
        crate::STATUS_OPEN,
        &format!("Not published: {}.", why.trim_end_matches('.')),
    );
    let summary = String::new();
    let (generator, preset) = (state.generator.clone(), state.preset.clone());
    let result = result(state, crate::package_path(state), &generator, &preset);
    end(state, Phase::Done, Outcome::Partial, summary, result)
}

/// When a pre-publish metadata decision has exactly one candidate backed by
/// real datasheet page evidence (`Source::Document`, page > 0) and no
/// ambiguity, return that candidate and its cited page so the run can
/// auto-settle it instead of pausing on a 1-option confirmation card.
fn single_verified(decision: &Decision) -> Option<(&Candidate, u32)> {
    if decision.candidates.len() != 1 {
        return None;
    }
    let only = &decision.candidates[0];
    if only
        .evidence
        .iter()
        .any(|e| e.location == PACKAGE_MISMATCH_LOCATION)
    {
        return None;
    }
    let page = only
        .evidence
        .iter()
        .find(|e| {
            e.source == Source::Document && e.page > 0 && !is_review_only_location(&e.location)
        })
        .map(|e| e.page)?;
    Some((only, page))
}

/// Settle `part/number` automatically when it has one verified datasheet
/// candidate (and never auto-settle a digitless word when `state.part` has a
/// digit-bearing code, NOR a partial match that leaves another digit-bearing
/// token behind in `rest_of(&state.part, &only.value)`); otherwise escalate
/// to `scheme_number_decision` or pause on `part/number` for review.
fn settle_number(state: &mut State, mut decision: Decision) -> Vec<Request> {
    if let Some((only, page)) = single_verified(&decision)
        && (!has_digit(&state.part) || has_digit(&only.value))
    {
        // Safety guard: forbid silent auto-settlement when `rest_of(&state.part, &only.value)`
        // still contains any digit-bearing token (e.g. `BZV55B5V1` left behind when only
        // packing suffix `L0G` matched).
        let leftover_digits: Vec<&str> = rest_of(&state.part, &only.value)
            .into_iter()
            .filter(|w| has_digit(w))
            .collect();
        if !leftover_digits.is_empty() {
            if state.ordering_scheme_page > 0 {
                let scheme_dec = scheme_number_decision(state, state.ordering_scheme_page);
                return put(state, "pub-number", Phase::PartNumber, scheme_dec, "");
            }
            let matched_val = only.value.clone();
            let leftover = leftover_digits.join(" ");
            decision.question = crate::pins::cut(format!(
                "Only \"{matched_val}\" matched on page {page}, leaving digit-bearing token \"{leftover}\" of \"{}\" unmatched. Submit the full printed order code, `scheme.segments`, or confirm:",
                state.part
            ));
            if let Some(cand) = decision.candidates.first_mut() {
                cand.title = crate::pins::cut(format!(
                    "{matched_val} (partial match on page {page}; \"{leftover}\" unmatched — confirm identity)"
                ));
                for ev in &mut cand.evidence {
                    ev.location = PARTIAL_CODE_LOCATION.into();
                }
            }
            return put(state, "pub-number", Phase::PartNumber, decision, "");
        }
        let value = normalize_hyphens(&only.value);
        let mut settled = decision;
        settled.answer = Some(answer(
            &value,
            "rule:printed-on-page",
            crate::pins::cut(format!("Printed on page {page}.")),
            vec![verified("printed-on-page", true, "")],
            Confidence::High,
        ));
        settled.status = Status::Settled;
        state.asking = None;
        state.mpn = value;
        let mut requests = vec![Request::Record {
            decisions: vec![settled],
        }];
        requests.extend(ask(state, "pub-reread", Phase::Manufacturer));
        return requests;
    }
    state.asking = Some(decision);
    ask(state, "pub-number", Phase::PartNumber)
}

/// Settle `part/manufacturer` automatically when it has one verified
/// datasheet candidate with alphabetic letters (not merely a `Source::Person`
/// fallback or a pure numeric code); otherwise ask the person to confirm.
fn settle_maker(state: &mut State, decision: Decision, by: &str) -> Vec<Request> {
    if let Some((only, page)) = single_verified(&decision)
        && has_letter(&only.value)
    {
        let value = only.value.clone();
        let mut settled = decision;
        settled.answer = Some(answer(
            &value,
            by,
            crate::pins::cut(format!("Printed on page {page}.")),
            vec![verified("printed-on-page", true, "")],
            Confidence::High,
        ));
        settled.status = Status::Settled;
        state.asking = None;
        state.manufacturer = value;
        state.mpn = strip_manufacturer_prefix(&state.mpn, &state.manufacturer);
        let mut requests = vec![Request::Record {
            decisions: vec![settled],
        }];
        requests.extend(crate::ratings::start(state));
        return requests;
    }
    put(state, "pub-maker", Phase::Manufacturer, decision, "")
}

/// Ask the person `decision` under `what`; a decision with nothing to
/// offer ends the step with `none`.
fn put(
    state: &mut State,
    what: &str,
    phase: Phase,
    decision: Decision,
    none: &str,
) -> Vec<Request> {
    if decision.candidates.is_empty() {
        return unpublished(state, none);
    }
    state.asking = Some(decision);
    ask(state, what, phase)
}

#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Text {
    #[serde(rename = "/text", default)]
    text: String,
}

#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Checked {
    #[serde(rename = "/result/publishable", default)]
    publishable: bool,
    #[serde(rename = "/result/publish_with/*/id", default)]
    with: Vec<u64>,
    #[serde(rename = "/result/publish_with/*/kind", default)]
    with_kinds: Vec<String>,
    #[serde(rename = "/result/publish_with/*/revision", default)]
    with_revisions: Vec<u64>,
    /// The Part draft's own pending revision.
    #[serde(rename = "/result/revision/kind", default)]
    kind: String,
    #[serde(rename = "/result/revision/id", default)]
    id: u64,
    #[serde(rename = "/result/revision/revision", default)]
    revision: u64,
    #[serde(rename = "/result/blocked_by/*/id", default)]
    blocked: Vec<u64>,
    #[serde(rename = "/result/findings/*/code", default)]
    codes: Vec<String>,
    #[serde(rename = "/result/findings/*/message", default)]
    messages: Vec<String>,
    #[serde(rename = "/result/findings/*/blocks", default)]
    blocks: Vec<Option<String>>,
}

impl Checked {
    /// What one publish makes: each lineage with the revision it gets,
    /// those it needs first, the Part last.
    fn makes(&self) -> String {
        let mut made: Vec<String> = self
            .with
            .iter()
            .zip(&self.with_kinds)
            .zip(&self.with_revisions)
            .map(|((id, kind), revision)| {
                format!("{} {id} at revision {revision}", kind.replace('_', " "))
            })
            .collect();
        made.push(format!(
            "{} {} at revision {}",
            self.kind.replace('_', " "),
            self.id,
            self.revision
        ));
        made.join("; ")
    }

    /// The messages of the findings that block.
    fn blocking(&self) -> String {
        let said: Vec<&str> = self
            .messages
            .iter()
            .zip(&self.blocks)
            .filter(|(_, blocks)| blocks.is_some())
            .map(|(message, _)| message.as_str())
            .collect();
        said.join(" ")
    }
}

/// A reply to one of this step's calls or reads.
pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
    cut: bool,
) -> Vec<Request> {
    if let Some(refusal) = refusal {
        let why = match what {
            // A following page that cannot be read asks the author instead of aborting.
            "pub-more" => return ask_unprinted_number(state),
            // Fallback maker doc unavailable: ask the model with what text we have.
            "pub-maker-doc" => {
                state.maker.attempt = 1;
                state.maker.note.clear();
                return ask(state, "pub-maker-read", Phase::Manufacturer);
            }
            // Rendered image unavailable: still ask the model with what text we have.
            "pub-maker-image" => return ask(state, "pub-maker-read", Phase::Manufacturer),
            // A folder already where their own library goes: added back.
            "pub-create" => {
                return finished(
                    state,
                    &format!(
                        "your library could not be made ({}), so a run in another project makes it again",
                        refusal.message
                    ),
                );
            }
            // Published in the project already: only the folder is not.
            "pub-sources" | "pub-preview" | "pub-folder-write" => {
                return finished(
                    state,
                    &format!(
                        "no library folder was written ({}), so a run in another project makes it again",
                        refusal.message
                    ),
                );
            }
            "pub-read" | "pub-reread" => {
                format!(
                    "the pages with its names could not be read ({})",
                    refusal.message
                )
            }
            "pub-part" => format!("its Part could not be drafted ({})", refusal.message),
            "pub-check" | "pub-dependency" | "pub-blocked" | "pub-check-meta"
            | "pub-check-codes" | "pub-check-page" | "pub-check-examples" => {
                state.check_scan = None;
                format!("its drafts could not be checked ({})", refusal.message)
            }
            "pub-report" => format!("no review report was built ({})", refusal.message),
            "pub-review" => format!("the review could not be checked ({})", refusal.message),
            _ => format!("publishing was refused: {}", refusal.message),
        };
        return unpublished(state, &crate::pins::cut(why));
    }
    match what {
        "pub-read" | "pub-more" => {
            let text: Text = decode!(state, view, "the engine's reply");
            if what == "pub-read" {
                state.name_text = handle;
                state.number_page = number_page(state);
                let target_raw = page_raw_text(&text.text, state.number_page);
                let check_text = target_raw.as_deref().unwrap_or(&text.text);
                state.number_page_blind =
                    !crate::searchable(check_text) || page_is_header_only_sparse(check_text);
            } else if state.number_search == 0 {
                let target_raw = page_raw_text(&text.text, state.number_page);
                let check_text = target_raw.as_deref().unwrap_or(&text.text);
                if crate::searchable(check_text) && !page_is_header_only_sparse(check_text) {
                    state.number_page_blind = false;
                }
            }
            let page = state.number_page;
            let lines = lines_of(&text.text, page);
            if state.ordering_scheme_page == 0
                && let Some(raw_page) = page_raw_text(&text.text, page)
                && pages_of(&text.text)
                    .iter()
                    .find(|p| p.page == page)
                    .is_some_and(|p| page_has_ordering_scheme(p, &raw_page, &state.part))
            {
                state.ordering_scheme_page = page;
            }
            let decision = number_decision(state, &text.text, page);
            match state.number_search {
                // Following the ordering table: the number is taken where
                // the table prints it.
                0 => {
                    if page == number_page(state)
                        && let Some((rows, header)) = table_of(&lines)
                    {
                        state.table_rows = rows;
                        state.table_header = header;
                    }
                    // A page is the table's when it is its first, or carries it
                    // on: repeats its header or holds its rows. The table ends
                    // at the first page that does neither.
                    let in_table = page == number_page(state) || continues(&lines, state);
                    if in_table && !decision.candidates.is_empty() {
                        return settle_number(state, decision);
                    }
                    if in_table && !state.table_rows.is_empty() && page < last_page(state) {
                        let next = page + 1;
                        state.number_page = next;
                        return ask(state, "pub-more", Phase::PartNumber);
                    }
                    // Image-only title page (no searchable text and no ordering
                    // table): offer visual-review MPN confirmation so the Part
                    // is preserved for human confirmation rather than dropped.
                    if state.pages.ordering == 0 {
                        if state.ordering_scheme_page > 0 {
                            let scheme_dec =
                                scheme_number_decision(state, state.ordering_scheme_page);
                            return put(state, "pub-number", Phase::PartNumber, scheme_dec, "");
                        }
                        if state.number_page_blind {
                            state.flag(
                                "part.number.visual_only",
                                None,
                                format!(
                                    "Page {page} has no searchable text; verify the part number visually."
                                ),
                            );
                            let visual = visual_number_decision(state, page);
                            return put(state, "pub-number", Phase::PartNumber, visual, "");
                        }
                        return ask_unprinted_number(state);
                    }
                    state.number_search = 1;
                    state.number_best = [0, 0];
                    state.number_page = 1;
                    ask(state, "pub-more", Phase::PartNumber)
                }
                // Searching the whole document: each page's best hit ranked,
                // a row of the table's shape above a value among values; a
                // mention in prose is never taken.
                1 => {
                    if let Some(rank) = page_rank(&text.text, page, &decision, &state.table_rows)
                        && rank > 0
                        && (state.number_best[0] == 0 || rank > state.number_best[1])
                    {
                        state.number_best = [page, rank];
                    }
                    if page < last_page(state) {
                        state.number_page = page + 1;
                        return ask(state, "pub-more", Phase::PartNumber);
                    }
                    if state.number_best[0] == 0 {
                        if state.ordering_scheme_page > 0 {
                            let scheme_dec =
                                scheme_number_decision(state, state.ordering_scheme_page);
                            return put(state, "pub-number", Phase::PartNumber, scheme_dec, "");
                        }
                        if state.number_page_blind {
                            let first = number_page(state);
                            state.flag(
                                "part.number.visual_only",
                                None,
                                format!(
                                    "Page {first} has no searchable text; verify the part number visually."
                                ),
                            );
                            let visual = visual_number_decision(state, first);
                            return put(state, "pub-number", Phase::PartNumber, visual, "");
                        }
                        return ask_unprinted_number(state);
                    }
                    state.number_search = 2;
                    state.number_page = state.number_best[0];
                    ask(state, "pub-more", Phase::PartNumber)
                }
                // The best hit's page, read again: the number as it prints it.
                _ => settle_number(state, decision),
            }
        }
        "pub-reread" => {
            let text: Text = decode!(state, view, "the engine's reply");
            let decision = maker_decision(state, &text.text);
            let has_doc_maker = decision
                .candidates
                .iter()
                .any(|c| c.evidence.iter().any(|e| e.source == Source::Document));
            // When ordering came from a separate datasheet that didn't print
            // the maker, fall back to page 1 of the main datasheet (`pages.document`).
            if !has_doc_maker && state.pages.has_separate_ordering_doc() {
                return ask(state, "pub-maker-doc", Phase::Manufacturer);
            }
            // The name holds no maker: the model reads it off the pages.
            if decision.candidates.is_empty() {
                state.asking = Some(decision);
                state.maker.attempt = 1;
                state.maker.note.clear();
                if state.number_page_blind && state.host_vision && state.maker.image.is_empty() {
                    return ask(state, "pub-maker-image", Phase::Manufacturer);
                }
                return ask(state, "pub-maker-read", Phase::Manufacturer);
            }
            settle_maker(state, decision, "rule:printed-on-page")
        }
        "pub-maker-doc" => {
            let text: Text = decode!(state, view, "the engine's reply");
            let decision = maker_decision_on_doc(state, &text.text, &state.pages.document);
            if decision.candidates.is_empty() {
                if crate::searchable(&text.text) {
                    state.name_text = handle;
                }
                state.asking = Some(decision);
                state.maker.attempt = 1;
                state.maker.note.clear();
                if state.number_page_blind && state.host_vision && state.maker.image.is_empty() {
                    return ask(state, "pub-maker-image", Phase::Manufacturer);
                }
                return ask(state, "pub-maker-read", Phase::Manufacturer);
            }
            settle_maker(state, decision, "rule:printed-on-page")
        }
        "pub-maker-image" => {
            state.maker.image = handle;
            ask(state, "pub-maker-read", Phase::Manufacturer)
        }
        // The pages again, for the model's quote.
        "pub-maker-cite" => {
            let text: Text = decode!(state, view, "the engine's reply");
            maker_cited(state, &text.text)
        }
        "pub-part" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Drafted {
                #[serde(rename = "/outcome/id", default)]
                id: u64,
            }
            let drafted: Drafted = decode!(state, view, "the engine's reply");
            state.ratings = Default::default();
            state.part_draft = drafted.id;
            ask(state, "pub-check", Phase::Checks)
        }
        "pub-check" => {
            if cut {
                return start_check_scan(state, what, handle);
            }
            let checked: Checked = decode!(state, view, "the engine's reply");
            state.publish_with = checked.with.clone();
            state.publishing = checked.makes();
            state.blocked = checked.blocked.clone();
            if !state.blocked.is_empty() {
                ask(state, "pub-blocked", Phase::Checks)
            } else if !checked.publishable {
                let why = crate::pins::cut(format!("its checks block it: {}", checked.blocking()));
                unpublished(state, &why)
            } else {
                state.review_findings.clear();
                state.review_cursor = 0;
                if checked.id != state.part_draft || !collect_findings(state, &checked) {
                    return incomplete_check(state);
                }
                next_check(state)
            }
        }
        "pub-dependency" => {
            if cut {
                return start_check_scan(state, what, handle);
            }
            let checked: Checked = decode!(state, view, "the engine's reply");
            if state.publish_with.get(state.review_cursor) != Some(&checked.id) {
                return incomplete_check(state);
            }
            if !checked.publishable {
                let why = crate::pins::cut(format!(
                    "a draft it is published with cannot publish: {}",
                    checked.blocking()
                ));
                return unpublished(state, &why);
            }
            if !collect_findings(state, &checked) {
                return incomplete_check(state);
            }
            state.review_cursor += 1;
            next_check(state)
        }
        "pub-blocked" => {
            if cut {
                return start_check_scan(state, what, handle);
            }
            let checked: Checked = decode!(state, view, "the engine's reply");
            let why = crate::pins::cut(format!(
                "a draft it is published with cannot publish: {}",
                checked.blocking()
            ));
            unpublished(state, &why)
        }
        "pub-check-meta" => {
            if cut {
                return incomplete_check(state);
            }
            let checked: Checked = decode!(state, view, "the engine's reply");
            let Some(scan) = state.check_scan.as_mut() else {
                return incomplete_check(state);
            };
            let origin = scan.origin.clone();
            scan.publishable = checked.publishable;
            scan.draft_id = checked.id;
            scan.makes = checked.makes();
            scan.with = checked.with;
            scan.blocked = checked.blocked;
            if origin == "pub-check" && !scan.blocked.is_empty() {
                state.publish_with = scan.with.clone();
                state.publishing = scan.makes.clone();
                state.blocked = scan.blocked.clone();
                state.check_scan = None;
                return ask(state, "pub-blocked", Phase::Checks);
            }
            if (origin == "pub-check" && checked.id != state.part_draft)
                || (origin == "pub-dependency"
                    && state.publish_with.get(state.review_cursor) != Some(&checked.id))
            {
                return incomplete_check(state);
            }
            ask(state, "pub-check-codes", Phase::Checks)
        }
        "pub-check-codes" => {
            if cut {
                let Some(scan) = state.check_scan.as_mut() else {
                    return incomplete_check(state);
                };
                scan.groups.clear();
                scan.overflow_nonblocking = 0;
                scan.page_offset = 0;
                scan.page_size = CHECK_PAGE_SIZE as u32;
                return ask(state, "pub-check-page", Phase::Checks);
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct CheckCodes {
                #[serde(rename = "/result/findings/*/code", default)]
                codes: Vec<String>,
                #[serde(rename = "/result/findings/*/blocks", default)]
                blocks: Vec<Option<String>>,
            }
            let parsed: CheckCodes = decode!(state, view, "the engine's reply");
            if parsed.codes.len() != parsed.blocks.len() {
                return incomplete_check(state);
            }
            let Some(scan) = state.check_scan.as_mut() else {
                return incomplete_check(state);
            };
            scan.groups.clear();
            scan.overflow_nonblocking = 0;
            for (idx, (code, blocks)) in parsed.codes.iter().zip(&parsed.blocks).enumerate() {
                scan.record(code, idx as u32, blocks.is_some());
            }
            begin_examples_or_finish(state)
        }
        "pub-check-page" => {
            if cut {
                let Some(scan) = state.check_scan.as_mut() else {
                    return incomplete_check(state);
                };
                if scan.page_size > 1 {
                    scan.page_size = (scan.page_size / 2).max(1);
                    return ask(state, "pub-check-page", Phase::Checks);
                }
                return incomplete_check(state);
            }
            let fields: BTreeMap<String, Option<String>> =
                decode!(state, view, "the engine's reply");
            let Some(scan) = state.check_scan.as_mut() else {
                return incomplete_check(state);
            };
            let size = (scan.page_size as usize).clamp(1, CHECK_PAGE_SIZE);
            let mut read = 0usize;
            let mut done = false;
            for offset in 0..size {
                let index = scan.page_offset.saturating_add(offset as u32);
                let code_key = format!("/result/findings/{index}/code");
                match fields.get(&code_key).and_then(|v| v.as_deref()) {
                    Some(code) => {
                        let blocks_key = format!("/result/findings/{index}/blocks");
                        let blocking = fields.get(&blocks_key).and_then(|v| v.as_deref()).is_some();
                        scan.record(code, index, blocking);
                        read += 1;
                    }
                    None => {
                        done = true;
                        break;
                    }
                }
            }
            if done || read < size {
                begin_examples_or_finish(state)
            } else {
                scan.page_offset = scan.page_offset.saturating_add(read as u32);
                ask(state, "pub-check-page", Phase::Checks)
            }
        }
        "pub-check-examples" => {
            if cut {
                let Some(scan) = state.check_scan.as_mut() else {
                    return incomplete_check(state);
                };
                if scan.example_batch > 1 {
                    scan.example_batch = (scan.example_batch / 2).max(1);
                    return ask(state, "pub-check-examples", Phase::Checks);
                }
                let cursor = scan.example_cursor as usize;
                let fallback = if let Ok(fields) =
                    crate::decoded::<BTreeMap<String, Option<String>>>(view, "the engine's reply")
                    && let Some(group) = scan.groups.get(cursor)
                    && let Some(Some(msg)) =
                        fields.get(&format!("/result/findings/{}/message", group.first_index))
                    && !msg.is_empty()
                {
                    crate::cut_to(msg, 160)
                } else {
                    "Inspect the draft check report for details.".into()
                };
                if let Some(group) = scan.groups.get_mut(cursor) {
                    group.example = fallback;
                }
                scan.example_cursor = scan.example_cursor.saturating_add(1);
                scan.example_batch = EXAMPLE_BATCH_SIZE as u32;
                if scan.example_cursor as usize >= scan.groups.len() {
                    return finish_check_scan(state);
                }
                return ask(state, "pub-check-examples", Phase::Checks);
            }
            let fields: BTreeMap<String, Option<String>> =
                decode!(state, view, "the engine's reply");
            let Some(scan) = state.check_scan.as_mut() else {
                return incomplete_check(state);
            };
            let start = scan.example_cursor as usize;
            let batch = (scan.example_batch as usize).clamp(1, EXAMPLE_BATCH_SIZE);
            let end = start.saturating_add(batch).min(scan.groups.len());
            for group in &mut scan.groups[start..end] {
                let key = format!("/result/findings/{}/message", group.first_index);
                let msg = fields
                    .get(&key)
                    .and_then(|v| v.as_deref())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Inspect the draft check report for details.");
                group.example = crate::cut_to(msg, 160);
            }
            scan.example_cursor = end as u32;
            scan.example_batch = EXAMPLE_BATCH_SIZE as u32;
            if end >= scan.groups.len() {
                finish_check_scan(state)
            } else {
                ask(state, "pub-check-examples", Phase::Checks)
            }
        }
        "pub-report" => {
            state.report = handle;
            ask(state, "pub-review", Phase::Review)
        }
        "pub-review" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Reviewed {
                #[serde(rename = "/accepted", default)]
                accepted: bool,
                #[serde(rename = "/problems", default)]
                problems: Vec<String>,
            }
            let reviewed: Reviewed = decode!(state, view, "the engine's reply");
            if reviewed.accepted {
                // The preview is the publish set's check: what one publish
                // makes, and that it passes the rules the publish applies.
                // (An ask-class entry has no dry run.)
                state.note = format!(
                    "publishable: {} new revisions: {}",
                    publish_set(state).len(),
                    state.publishing
                );
                let decision = publish_decision(state);
                put(state, "pub-ask", Phase::Publish, decision, "")
            } else {
                let why = crate::pins::cut(format!(
                    "the review report is not accepted: {}",
                    reviewed.problems.join("; ")
                ));
                unpublished(state, &why)
            }
        }
        "pub-publish" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Published {
                #[serde(rename = "/outcome/revisions/*/kind", default)]
                kinds: Vec<String>,
                #[serde(rename = "/outcome/revisions/*/id", default)]
                ids: Vec<u64>,
                #[serde(rename = "/outcome/revisions/*/revision", default)]
                revisions: Vec<u64>,
            }
            let published: Published = decode!(state, view, "the engine's reply");
            // The made component's new revision: what a parent run places.
            state.published_revision = published
                .kinds
                .iter()
                .zip(&published.ids)
                .zip(&published.revisions)
                .find(|((kind, id), _)| *kind == "component" && **id == state.root_id)
                .map_or(0, |(_, revision)| *revision);
            // The Part it made: what a library folder is given.
            state.published_part = published
                .kinds
                .iter()
                .zip(&published.ids)
                .zip(&published.revisions)
                .find(|((kind, _), _)| *kind == "part")
                .map_or([0, 0], |((_, id), revision)| [*id, *revision]);
            if state.published_part[0] == 0 {
                return finished(state, "no Part was published to give a library folder");
            }
            ask(state, "pub-sources", Phase::Publish)
        }
        "pub-sources" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Folder {
                #[serde(default)]
                writable: bool,
                #[serde(default)]
                state: String,
                #[serde(default)]
                library: String,
                #[serde(default)]
                name: String,
                #[serde(default)]
                path: String,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Sources {
                #[serde(rename = "/sources", default)]
                sources: Vec<Folder>,
                #[serde(rename = "/personal", default)]
                personal: Option<String>,
            }
            let sources: Sources = decode!(state, view, "the engine's reply");
            let personal = sources.personal.filter(|p| !p.is_empty());
            // Their own library is offered whether or not other folders
            // take writes: made on their yes where the host keeps it, unless
            // it is a source already (then it is the first folder offered).
            let mine = |f: &Folder| personal.as_deref() == Some(f.path.as_str());
            let made = sources.sources.iter().any(mine);
            let mut folders: Vec<&Folder> = sources
                .sources
                .iter()
                .filter(|f| f.writable && f.state == "ready" && !f.library.is_empty())
                .collect();
            folders.sort_by_key(|f| !mine(f));
            state.folders = folders
                .into_iter()
                .take(MAX_CANDIDATES.saturating_sub(2))
                .map(|f| [f.library.clone(), f.name.clone()])
                .collect();
            state.personal = match personal {
                Some(path) if !made => path,
                _ => String::new(),
            };
            if state.folders.is_empty() && state.personal.is_empty() {
                return finished(
                    state,
                    "you have no library folder that takes writes, so a run in another project makes it again; add one under Library sources to keep parts for every project",
                );
            }
            state.asking = Some(folder_decision(state));
            ask(state, "pub-folder", Phase::Publish)
        }
        "pub-create" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Made {
                #[serde(rename = "/created/library", default)]
                created: String,
                #[serde(rename = "/added/library", default)]
                added: String,
            }
            let made: Made = decode!(state, view, "the engine's reply");
            state.folder[0] = if made.created.is_empty() {
                made.added
            } else {
                made.created
            };
            if state.folder[0].is_empty() {
                return finished(
                    state,
                    "your library was made but names no library, so nothing was written to it",
                );
            }
            ask(state, "pub-preview", Phase::Publish)
        }
        "pub-preview" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Preview {
                #[serde(rename = "/result/used", default)]
                used: Vec<String>,
                #[serde(rename = "/result/origins/*/direction", default)]
                origins: Vec<String>,
            }
            let preview: Preview = decode!(state, view, "the engine's reply");
            state.folder_preview = format!(
                "{} revisions, {} of them new to the folder",
                preview.origins.len(),
                preview.used.len()
            );
            // The person chose the folder (or to create theirs): the
            // preview is what the write will do there, and it is written.
            ask(state, "pub-folder-write", Phase::Publish)
        }
        "pub-folder-write" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Written {
                #[serde(rename = "/written/records", default)]
                records: Vec<String>,
                #[serde(rename = "/written/unchanged", default)]
                unchanged: Vec<String>,
            }
            let written: Written = decode!(state, view, "the engine's reply");
            let what = format!(
                "{} records written, {} the folder held unchanged",
                written.records.len(),
                written.unchanged.len()
            );
            let mut decision = folder_decision(state);
            let chosen = state.folder_choice.clone();
            // What the card did not know yet: what the write would make in
            // the folder chosen.
            for candidate in &mut decision.candidates {
                if candidate.value == chosen {
                    candidate.evidence.push(Evidence {
                        source: Source::Check,
                        reference: "library.promote_preview".into(),
                        page: 0,
                        location: state.folder[1].clone(),
                        quote: state.folder_preview.clone(),
                    });
                }
            }
            let folder_by = crate::respondent(&state.folder_actor);
            decision.answer = Some(answer(
                &chosen,
                folder_by,
                format!("Chosen by {}.", crate::actor_phrase(folder_by)),
                vec![verified("folder-written", true, &what)],
                Confidence::High,
            ));
            decision.status = Status::Settled;
            let mut requests = vec![Request::Record {
                decisions: vec![decision],
            }];
            let folder = if state.creating {
                format!(
                    "{}, which this run created at {}",
                    state.folder[1], state.personal
                )
            } else {
                state.folder[1].clone()
            };
            requests.extend(finished(
                state,
                &format!("and in your library folder {folder} ({what}), where a run in any project finds it"),
            ));
            requests
        }
        "pub-verify-mpn" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Text {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let text: Text = decode!(state, view, "the engine's reply");
            verify_custom_mpn(state, &text.text)
        }
        "pub-verify-scheme" => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Text {
                #[serde(rename = "/text", default)]
                text: String,
            }
            let text: Text = decode!(state, view, "the engine's reply");
            verify_composed_scheme(state, &text.text)
        }
        _ => Vec::new(),
    }
}

/// Parse a strictly positive decimal string into fixed-point `value * 1_000_000`
/// using integer-only arithmetic (WASM deterministic profile). Rejects zero,
/// signs, leading/trailing dots, and non-digit characters.
fn parse_pos_decimal_micros(s: &str) -> Option<u128> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (int_s, frac_s) = match trimmed.split_once('.') {
        Some((i, f)) => {
            if i.is_empty() || f.is_empty() || f.contains('.') {
                return None;
            }
            (i, f)
        }
        None => (trimmed, ""),
    };
    if int_s.len() > 10
        || frac_s.len() > 6
        || !int_s.bytes().all(|b| b.is_ascii_digit())
        || !frac_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut val: u128 = 0;
    for b in int_s.bytes() {
        val = val.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
    }
    for b in frac_s.bytes() {
        val = val.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
    }
    for _ in frac_s.len()..6 {
        val = val.checked_mul(10)?;
    }
    (val > 0).then_some(val)
}

/// Whether pre-normalized `norm` prints the OMRON-style coil voltage rule:
/// `"add the rated coil voltage"` / `"specify the rated coil voltage"` together
/// with at least one `DC<M>` / `AC<M>` example token (e.g. `G5V-1 DC5`).
fn scheme_has_rated_coil_rule_norm(norm: &str) -> bool {
    if !norm.contains("add the rated coil voltage")
        && !norm.contains("specify the rated coil voltage")
    {
        return false;
    }
    norm.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|' | '"' | '\''
            )
    })
    .any(|tok| {
        let t = tok.strip_prefix('-').unwrap_or(tok);
        let rest = t.strip_prefix("dc").or_else(|| t.strip_prefix("ac"));
        rest.is_some_and(|n| parse_pos_decimal_micros(n).is_some())
    })
}

/// Narrowly scoped OMRON rated-coil-voltage check: accepts non-leading segment
/// `DC<N>` / `AC<N>` (or `-DC<N>` / `-AC<N>`) ONLY when `quote` prints
/// `<N> VDC` / `<N>VDC` (or `<N> VAC` / `<N>VAC`) at exact token boundaries.
fn rated_coil_voltage_segment_ok(seg_text: &str, quote: &str) -> bool {
    let seg_low = normalize_hyphens(seg_text.trim()).to_lowercase();
    let seg_clean = seg_low.strip_prefix('-').unwrap_or(&seg_low);
    let (want_unit, num_str) = if let Some(n) = seg_clean.strip_prefix("dc") {
        ("vdc", n)
    } else if let Some(n) = seg_clean.strip_prefix("ac") {
        ("vac", n)
    } else {
        return false;
    };
    let Some(want_val) = parse_pos_decimal_micros(num_str) else {
        return false;
    };
    let q_low = normalize_hyphens(quote).to_lowercase();
    let toks: Vec<&str> = q_low
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|' | '/' | '=')
        })
        .map(|t| t.trim_end_matches(is_trailing_footnote_mark))
        .filter(|t| !t.is_empty())
        .collect();
    for (i, &tok) in toks.iter().enumerate() {
        if let Some(num_part) = tok.strip_suffix(want_unit)
            && parse_pos_decimal_micros(num_part) == Some(want_val)
        {
            return true;
        }
        if parse_pos_decimal_micros(tok) == Some(want_val)
            && toks.get(i + 1).copied() == Some(want_unit)
        {
            return true;
        }
    }
    false
}

/// Extract printed `Frequency Range` bounds across all read pages in micro-kHz
/// (so `1 kHz = 1_000_000`, `1 MHz = 1_000_000_000`).
fn extract_frequency_ranges(text: &str) -> Vec<(u128, u128)> {
    fn parse_freq_tok(tok: &str) -> Option<(u128, Option<u128>)> {
        let clean = tok
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|'))
            .trim_end_matches(is_trailing_footnote_mark);
        if let Some(num) = clean.strip_suffix("mhz") {
            return Some((parse_pos_decimal_micros(num)?, Some(1000)));
        }
        if let Some(num) = clean.strip_suffix("khz") {
            return Some((parse_pos_decimal_micros(num)?, Some(1)));
        }
        Some((parse_pos_decimal_micros(clean)?, None))
    }
    let mut ranges: Vec<(u128, u128)> = Vec::new();
    let norm = normalize_hyphens(text).to_lowercase();
    for line in norm.lines() {
        if !line.contains("frequency range")
            && !line.contains("freq. range")
            && !line.contains("freq range")
        {
            continue;
        }
        let line_default_scale: Option<u128> = if line.contains("mhz") && !line.contains("khz") {
            Some(1000)
        } else if line.contains("khz") && !line.contains("mhz") {
            Some(1)
        } else {
            None
        };
        let toks: Vec<&str> = line
            .split_whitespace()
            .map(|t| {
                t.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|'))
            })
            .filter(|t| !t.is_empty())
            .collect();
        let push_range = |ranges: &mut Vec<(u128, u128)>,
                          lo_m: u128,
                          lo_s: Option<u128>,
                          hi_m: u128,
                          hi_s: Option<u128>,
                          next_tok: Option<&str>| {
            let trail_s = match next_tok {
                Some("mhz") => Some(1000),
                Some("khz") => Some(1),
                _ => None,
            };
            let hi_scale = hi_s.or(trail_s).or(line_default_scale);
            let lo_scale = lo_s.or(hi_scale);
            if let (Some(ls), Some(hs)) = (lo_scale, hi_scale)
                && let (Some(lo), Some(hi)) = (lo_m.checked_mul(ls), hi_m.checked_mul(hs))
                && lo < hi
                && !ranges.contains(&(lo, hi))
            {
                ranges.push((lo, hi));
            }
        };
        // 1. Compact `<lo>-<hi>[mhz|khz]` or `<lo>~<hi>[mhz|khz]`.
        for (i, &tok) in toks.iter().enumerate() {
            if let Some((a, b)) = tok.split_once('-').or_else(|| tok.split_once('~'))
                && let (Some((lm, ls)), Some((hm, hs))) = (parse_freq_tok(a), parse_freq_tok(b))
            {
                push_range(&mut ranges, lm, ls, hm, hs, toks.get(i + 1).copied());
            }
        }
        // 2. Spaced `<lo> [unit] (to|-|~) <hi> [unit]`.
        for i in 0..toks.len() {
            let Some((lm, mut ls)) = parse_freq_tok(toks[i]) else {
                continue;
            };
            let mut cursor = i + 1;
            if ls.is_none() && cursor < toks.len() {
                if toks[cursor] == "mhz" {
                    ls = Some(1000);
                    cursor += 1;
                } else if toks[cursor] == "khz" {
                    ls = Some(1);
                    cursor += 1;
                }
            }
            if cursor < toks.len() && matches!(toks[cursor], "to" | "-" | "~" | "thru" | "through")
            {
                cursor += 1;
                if let Some(&hi_tok) = toks.get(cursor)
                    && let Some((hm, hs)) = parse_freq_tok(hi_tok)
                {
                    push_range(&mut ranges, lm, ls, hm, hs, toks.get(cursor + 1).copied());
                }
            }
        }
        // 3. Tabular `Frequency Range (MHz) 8.000 50.000` (two bare numbers on line).
        if ranges.is_empty() && line_default_scale.is_some() {
            let nums: Vec<u128> = toks
                .iter()
                .filter_map(|t| parse_freq_tok(t).map(|(v, _)| v))
                .collect();
            if nums.len() == 2 && nums[0] < nums[1] {
                push_range(&mut ranges, nums[0], None, nums[1], None, None);
            }
        }
    }
    ranges
}

/// Extract printed minimum bound (`"minimum <N>pf"` / `"min <N>"` / `"min. <N>"`)
/// from `quote` (or lines of `raw` mentioning load capacitance / ESR) in micro-units.
fn extract_min_bound_micros(quote: &str, raw: &str, is_esr: bool) -> Option<u128> {
    let scan_str = |s: &str| -> Option<u128> {
        let low = normalize_hyphens(s).to_lowercase();
        let toks: Vec<&str> = low
            .split(|c: char| {
                c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '|')
            })
            .filter(|t| !t.is_empty())
            .collect();
        for (i, &tok) in toks.iter().enumerate() {
            let clean = tok.trim_end_matches('.');
            if matches!(clean, "minimum" | "min")
                && let Some(&next) = toks.get(i + 1)
            {
                let stripped = next
                    .trim_end_matches("pf")
                    .trim_end_matches("ohm")
                    .trim_end_matches('ω')
                    .trim_start_matches('r');
                if let Some(v) = parse_pos_decimal_micros(stripped) {
                    return Some(v);
                }
            }
        }
        None
    };
    if let Some(v) = scan_str(quote) {
        return Some(v);
    }
    for line in raw.lines() {
        let low = line.to_ascii_lowercase();
        let relevant = if is_esr {
            low.contains("esr")
        } else {
            low.contains("load capacitance") || low.contains("cl in pf")
        };
        if relevant && let Some(v) = scan_str(line) {
            return Some(v);
        }
    }
    None
}

/// Validate a customer-specified non-leading segment on a scheme page where
/// `quote` verbatim prints `"please specify"` / `"specify a value"` /
/// `"customer specified"`:
/// - Frequency (`"frequency"` + `"mhz"`/`"khz"`): positive decimal (+ optional
///   matching unit) within any printed `Frequency Range <lo> ... <hi>` across
///   all read pages (`all_text`).
/// - Load capacitance / ESR (`"load capacitance"` / `"cl in pf"` / `"esr"`):
///   positive number (or `R<num>` for ESR) respecting any printed `min`/`minimum`
///   bound.
fn customer_specified_segment_ok(
    seg_text: &str,
    quote: &str,
    page_raw: &str,
    all_text: &str,
) -> bool {
    let q_low = collapse_norm(quote);
    if !q_low.contains("please specify")
        && !q_low.contains("specify a value")
        && !q_low.contains("customer specified")
        && !q_low.contains("customer-specified")
    {
        return false;
    }
    let seg_low = normalize_hyphens(seg_text.trim()).to_lowercase();
    let s = seg_low.strip_prefix('-').unwrap_or(&seg_low);
    if s.is_empty() {
        return false;
    }
    // 1. Customer-specified frequency (`"frequency"` + `"mhz"` / `"khz"`).
    let q_mhz = q_low.contains("mhz");
    let q_khz = q_low.contains("khz");
    if q_low.contains("frequency") && (q_mhz || q_khz) {
        let (num_str, seg_scale): (&str, Option<u128>) = if let Some(n) = s.strip_suffix("mhz") {
            if !q_mhz {
                return false;
            }
            (n, Some(1000))
        } else if let Some(n) = s.strip_suffix("khz") {
            if !q_khz {
                return false;
            }
            (n, Some(1))
        } else if let Some(n) = s.strip_suffix('m') {
            if !q_mhz {
                return false;
            }
            (n, Some(1000))
        } else if let Some(n) = s.strip_suffix('k') {
            if !q_khz {
                return false;
            }
            (n, Some(1))
        } else {
            let inferred = if q_mhz && !q_khz {
                Some(1000)
            } else if q_khz && !q_mhz {
                Some(1)
            } else {
                None
            };
            (s, inferred)
        };
        let Some(num_micros) = parse_pos_decimal_micros(num_str) else {
            return false;
        };
        let ranges = extract_frequency_ranges(all_text);
        if !ranges.is_empty() {
            let scale = seg_scale.unwrap_or(1000);
            let Some(val) = num_micros.checked_mul(scale) else {
                return false;
            };
            return ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&val));
        }
        return true;
    }
    // 2. Customer-specified load capacitance / ESR.
    let is_esr = q_low.contains("esr");
    let is_cl = q_low.contains("load capacitance") || q_low.contains("cl in pf");
    if is_cl || is_esr {
        let num_str = if is_esr {
            s.strip_prefix('r')
                .unwrap_or(s)
                .trim_end_matches("ohm")
                .trim_end_matches('ω')
        } else {
            s.strip_suffix("pf").unwrap_or(s)
        };
        let Some(val_micros) = parse_pos_decimal_micros(num_str) else {
            return false;
        };
        // Reject implausible garbage magnitudes (> 10_000 pF / Ohm).
        if val_micros > 10_000_000_000 {
            return false;
        }
        if let Some(min_micros) = extract_min_bound_micros(quote, page_raw, is_esr)
            && val_micros < min_micros
        {
            return false;
        }
        return true;
    }
    false
}

/// On a page with explicit `"base part number"` / `"base p/n"` + `"suffix"`
/// header, verify a `scheme.segments` entry drawn from a single base + 1..=3
/// adjacent hyphen-prefixed suffix ordering row (e.g. `PSM712  -LF  -T7`).
fn base_suffix_scheme_row_ok(seg_text: &str, quote: &str, part: &str) -> bool {
    let seg_low = normalize_hyphens(seg_text.trim()).to_lowercase();
    if seg_low.is_empty() {
        return false;
    }
    let norm = normalize_hyphens(quote);
    for line in norm.lines() {
        let toks: Vec<String> = line
            .split_whitespace()
            .map(word)
            .filter(|w| !w.is_empty())
            .collect();
        if toks.len() < 2 {
            continue;
        }
        for start in 0..toks.len() {
            let base = &toks[start];
            if base.len() < 3
                || base.starts_with('-')
                || !has_letter(base)
                || !has_digit(base)
                || !shares_part_prefix(base, part)
            {
                continue;
            }
            let mut suffixes: Vec<&str> = Vec::new();
            for k in 1..=3 {
                let Some(suf) = toks.get(start + k) else {
                    break;
                };
                if suf.starts_with('-')
                    && suf.len() >= 2
                    && suf[1..]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    suffixes.push(suf.as_str());
                } else {
                    break;
                }
            }
            if suffixes.is_empty() {
                continue;
            }
            if base == &seg_low {
                return true;
            }
            if suffixes.iter().any(|&suf| {
                suf == seg_low
                    || (!seg_low.starts_with('-')
                        && suf.strip_prefix('-') == Some(seg_low.as_str()))
            }) {
                return true;
            }
        }
    }
    false
}

/// On `"ordering grid"` pages (e.g. GCT `MEM2075-00-140-01-A`), accept a
/// fixed-box token from the grid line directly under `"ordering grid"` when
/// ALL tokens on that grid line are short code tokens whose ordered join
/// (optionally prefixed by the standalone base part-number line immediately
/// above `"ordering grid"`, e.g. `MEM2075\nOrdering Grid\n00 140 01 A`) matches
/// `concatenated` (ignoring hyphens/spaces).
fn ordering_grid_fixed_box_ok(
    seg_text: &str,
    quote: &str,
    page_raw: &str,
    concatenated: &str,
) -> bool {
    let seg_low = normalize_hyphens(seg_text.trim()).to_lowercase();
    let q_norm = collapse_norm(quote);
    if seg_low.is_empty() || q_norm.is_empty() {
        return false;
    }
    if !q_norm
        .split(|c: char| c.is_whitespace() || matches!(c, '-' | '/' | '|'))
        .any(|t| t == seg_low)
    {
        return false;
    }
    let concat_compact: String = normalize_hyphens(concatenated)
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let non_empty: Vec<&str> = page_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for (idx, line) in non_empty.iter().enumerate() {
        let heading_norm = collapse_norm(line);
        if !heading_norm.contains("ordering grid") {
            continue;
        }
        let Some(&grid_line) = non_empty.get(idx + 1) else {
            continue;
        };
        let grid_norm = collapse_norm(grid_line);
        let raw_toks: Vec<&str> = grid_norm.split_whitespace().collect();
        if raw_toks.len() < 2 {
            continue;
        }
        let mut code_toks: Vec<&str> = Vec::new();
        let mut all_short_code = true;
        for &tok in &raw_toks {
            if matches!(tok, "-" | "/" | "|") {
                continue;
            }
            if tok.len() > 12
                || !tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                all_short_code = false;
                break;
            }
            code_toks.push(tok);
        }
        if !all_short_code || code_toks.len() < 2 {
            continue;
        }
        if !code_toks.iter().any(|&t| t == seg_low) {
            continue;
        }
        let grid_joined_alnum: String = code_toks
            .iter()
            .flat_map(|t| t.chars())
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let mut matched_prefix_norm: Option<String> = None;
        let full_match = if grid_joined_alnum == concat_compact {
            true
        } else {
            let mut found = false;
            for back in 1..=2 {
                let Some(prev_line) = idx.checked_sub(back).and_then(|i| non_empty.get(i)) else {
                    break;
                };
                let prev_norm = collapse_norm(prev_line);
                if prev_norm.split_whitespace().count() != 1
                    || prev_norm.len() < 2
                    || prev_norm.len() > 16
                    || !prev_norm
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    continue;
                }
                let prev_alnum: String = prev_norm
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect();
                if format!("{prev_alnum}{grid_joined_alnum}") == concat_compact {
                    matched_prefix_norm = Some(prev_norm);
                    found = true;
                    break;
                }
            }
            found
        };
        if !full_match {
            continue;
        }
        let block_norm = match matched_prefix_norm {
            Some(pref) => format!("{pref} {heading_norm} {grid_norm}"),
            None => format!("{heading_norm} {grid_norm}"),
        };
        if block_norm.contains(&q_norm)
            && (grid_norm.contains(&q_norm) || q_norm.contains(&grid_norm))
        {
            return true;
        }
    }
    false
}

/// Structured horizontal packaging/ordering table row binding a base part
/// number cell (`Part No.`) and its taping/packing suffix cell (`Taping code`)
/// on the same row (e.g. ROHM `DTC123JKA SOT-346 2928 T146 180 8 3000 E42`).
#[derive(Clone, Debug)]
struct TapingCodeRow {
    raw_line: String,
    raw_norm: String,
    base: String,
    taping: String,
}

#[derive(Clone, Debug)]
struct TapingCodeTable {
    rows: Vec<TapingCodeRow>,
}

/// Parse a horizontal table header string into `(total_cols, base_col, taping_col)`
/// using longest-first known packaging/ordering column phrases. Returns `None`
/// unless the entire header consists of recognized column labels containing
/// distinct `Base` (`Part No.` / `Type`) and `Taping` (`Taping code` / `Packing code`)
/// columns.
fn parse_taping_header_columns(header_norm: &str) -> Option<(usize, usize, usize)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ColKind {
        Base,
        Taping,
        Marking,
        Other,
    }
    const PHRASES: &[(&str, ColKind)] = &[
        ("basic ordering unit (pcs)", ColKind::Other),
        ("packing quantity (pcs)", ColKind::Other),
        ("basic ordering unit", ColKind::Other),
        ("reel diameter (mm)", ColKind::Other),
        ("min. packing unit", ColKind::Other),
        ("base part number", ColKind::Base),
        ("packing quantity", ColKind::Other),
        ("tape width (mm)", ColKind::Other),
        ("reel size (mm)", ColKind::Other),
        ("quantity (pcs)", ColKind::Other),
        ("packaging code", ColKind::Taping),
        ("device marking", ColKind::Marking),
        ("reel diameter", ColKind::Other),
        ("embossed tape", ColKind::Other),
        ("package size", ColKind::Other),
        ("package name", ColKind::Other),
        ("packing unit", ColKind::Other),
        ("packing code", ColKind::Taping),
        ("marking code", ColKind::Marking),
        ("part marking", ColKind::Marking),
        ("part number", ColKind::Base),
        ("taping code", ColKind::Taping),
        ("tape width", ColKind::Other),
        ("reel size", ColKind::Other),
        ("tape code", ColKind::Taping),
        ("qty (pcs)", ColKind::Other),
        ("base p/n", ColKind::Base),
        ("part no.", ColKind::Base),
        ("type no.", ColKind::Base),
        ("quantity", ColKind::Other),
        ("packaging", ColKind::Other),
        ("shipping", ColKind::Other),
        ("part no", ColKind::Base),
        ("type no", ColKind::Base),
        ("package", ColKind::Other),
        ("packing", ColKind::Other),
        ("marking", ColKind::Marking),
        ("status", ColKind::Other),
        ("grade", ColKind::Other),
        ("type", ColKind::Base),
        ("rohs", ColKind::Other),
        ("note", ColKind::Other),
        ("qty", ColKind::Other),
    ];
    let mut rest = header_norm.trim();
    if rest.is_empty() {
        return None;
    }
    let mut cols: Vec<ColKind> = Vec::new();
    while !rest.is_empty() {
        let mut matched = None;
        for &(phrase, kind) in PHRASES {
            if let Some(after) = rest.strip_prefix(phrase)
                && (after.is_empty() || after.starts_with(' '))
            {
                matched = Some((kind, after.trim_start()));
                break;
            }
        }
        let (kind, mut next) = matched?;
        // Consume an optional trailing unit parenthetical such as `(mm)` / `(pcs)`.
        if next.starts_with('(')
            && let Some(close) = next.find(')')
        {
            let unit = &next[1..close];
            if !unit.is_empty()
                && unit.len() <= 8
                && unit.bytes().all(|b| b.is_ascii_alphabetic() || b == b'.')
            {
                next = next[close + 1..].trim_start();
            }
        }
        cols.push(kind);
        rest = next;
    }
    let mut base_col: Option<usize> = None;
    let mut taping_col: Option<usize> = None;
    for (idx, &k) in cols.iter().enumerate() {
        match k {
            ColKind::Base => {
                if base_col.is_some() {
                    return None;
                }
                base_col = Some(idx);
            }
            ColKind::Taping => {
                if taping_col.is_some() {
                    return None;
                }
                taping_col = Some(idx);
            }
            ColKind::Marking | ColKind::Other => {}
        }
    }
    let (Some(b), Some(t)) = (base_col, taping_col) else {
        return None;
    };
    if b == t || cols.len() < 2 {
        return None;
    }
    Some((cols.len(), b, t))
}

fn looks_like_taping_table_base_token(tok: &str) -> bool {
    let clean = normalize_hyphens(
        tok.trim()
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '[' | ']' | '|' | '"' | '\'')),
    )
    .to_lowercase();
    clean.len() >= 3
        && !clean.starts_with('-')
        && !clean.starts_with('(')
        && has_letter(&clean)
        && has_digit(&clean)
        && !is_density_token(&clean)
        && package_family(&clean).is_none()
        && clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn collapse_row_cells(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = Vec::new();
    for raw_tok in line.split_whitespace() {
        let tok = normalize_hyphens(raw_tok).to_lowercase();
        if tok.starts_with('(') && tok.ends_with(')') && !cells.is_empty() {
            if let Some(last) = cells.last_mut() {
                last.push(' ');
                last.push_str(&tok);
            }
        } else {
            cells.push(tok);
        }
    }
    cells
}

/// Extract structured horizontal `Part No.` + `Taping code` tables from `page_raw`.
fn parse_taping_code_table(page_raw: &str) -> Option<TapingCodeTable> {
    let lines: Vec<&str> = page_raw.lines().collect();
    let mut rows: Vec<TapingCodeRow> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line_norm = collapse_norm(lines[i]);
        let starts_base_hdr = [
            "part no.",
            "part no",
            "part number",
            "base part number",
            "base p/n",
            "type no.",
            "type no",
            "type",
        ]
        .iter()
        .any(|p| {
            line_norm
                .strip_prefix(p)
                .is_some_and(|after| after.is_empty() || after.starts_with(' '))
        });
        if !starts_base_hdr {
            i += 1;
            continue;
        }
        let mut hdr_parts: Vec<String> = Vec::new();
        let mut j = i;
        let max_hdr = (i + 16).min(lines.len());
        while j < max_hdr {
            let trimmed = lines[j].trim();
            if trimmed.is_empty() {
                j += 1;
                break;
            }
            let first_tok = trimmed.split_whitespace().next().unwrap_or("");
            if j > i && looks_like_taping_table_base_token(first_tok) {
                break;
            }
            hdr_parts.push(collapse_norm(trimmed));
            j += 1;
        }
        let header_norm = hdr_parts.join(" ");
        let Some((total_cols, base_col, taping_col)) = parse_taping_header_columns(&header_norm)
        else {
            i += 1;
            continue;
        };
        // Skip at most one blank separator line between header and first data row.
        if j < lines.len() && lines[j].trim().is_empty() {
            j += 1;
        }
        let mut k = j;
        while k < lines.len() {
            let trimmed = lines[k].trim();
            if trimmed.is_empty() {
                break;
            }
            let low = trimmed.to_ascii_lowercase();
            if low.contains("www.")
                || low.contains("http://")
                || low.contains("https://")
                || low.contains("copyright")
                || low.contains('©')
            {
                break;
            }
            let cells = collapse_row_cells(trimmed);
            let extracted = if cells.len() == total_cols {
                Some((cells[base_col].as_str(), cells[taping_col].as_str()))
            } else if cells.len() > total_cols
                && cells.len() <= total_cols + 2
                && base_col == 0
                && taping_col > base_col
            {
                let from_right = total_cols - taping_col;
                cells
                    .len()
                    .checked_sub(from_right)
                    .map(|idx| (cells[0].as_str(), cells[idx].as_str()))
            } else {
                None
            };
            let Some((base_raw, taping_raw)) = extracted else {
                break;
            };
            let base = base_raw
                .trim_end_matches(is_trailing_footnote_mark)
                .to_string();
            let taping = taping_raw
                .trim_end_matches(is_trailing_footnote_mark)
                .to_string();
            let base_ok = looks_like_taping_table_base_token(&base);
            let taping_ok = (1..=8).contains(&taping.len())
                && !is_pure_digits(&taping)
                && taping.bytes().any(|b| b.is_ascii_alphabetic())
                && taping
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && package_family(&taping).is_none();
            if !base_ok || !taping_ok {
                break;
            }
            rows.push(TapingCodeRow {
                raw_line: trimmed.to_string(),
                raw_norm: collapse_norm(trimmed),
                base,
                taping,
            });
            k += 1;
        }
        i = k.max(i + 1);
    }
    (!rows.is_empty()).then_some(TapingCodeTable { rows })
}

/// Match a `scheme.segments` entry against a structured horizontal `Part No.` +
/// `Taping code` table row, requiring BOTH the base part number and taping code
/// to come from the SAME row and compose to `concat_low` (never borrowing a
/// taping code from another row or misreading the Marking column as a suffix).
fn taping_code_row_match<'a>(
    table: &'a TapingCodeTable,
    seg_text: &str,
    quote_norm: &str,
    concat_low: &str,
) -> Option<&'a TapingCodeRow> {
    let seg_low = normalize_hyphens(seg_text.trim()).to_lowercase();
    if seg_low.is_empty() {
        return None;
    }
    for row in &table.rows {
        if !quote_norm.contains(&row.raw_norm) {
            continue;
        }
        let joined = format!("{}{}", row.base, row.taping);
        let joined_dash = format!("{}-{}", row.base, row.taping);
        if joined != concat_low && joined_dash != concat_low {
            continue;
        }
        if seg_low == row.base
            || seg_low == row.taping
            || (!seg_low.starts_with('-') && row.taping.strip_prefix('-') == Some(seg_low.as_str()))
        {
            return Some(row);
        }
    }
    None
}

/// Whether `seg_text` matches a visual placeholder format token inside `quote`
/// (e.g. `12.000000` against `XX.XXXXXX` or `XX.XXXXXX (Freq. MHz)`).
fn segment_matches_visual_placeholder(seg_text: &str, quote: &str) -> bool {
    let seg = normalize_hyphens(seg_text.trim());
    if seg.len() < 2 || !has_digit(&seg) {
        return false;
    }
    let is_ph = |c: char| {
        matches!(
            c,
            'X' | 'Y' | 'Z' | 'N' | 'x' | 'y' | 'z' | 'n' | '#' | '□' | '☐'
        )
    };
    let is_sep = |c: char| matches!(c, '.' | '-' | '/');
    for raw_tok in quote.split(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '=' | ',' | ';' | '(' | ')' | '[' | ']' | '|')
    }) {
        let pat = normalize_hyphens(raw_tok.trim());
        if pat.len() < 2 {
            continue;
        }
        let ph_count = pat.chars().filter(|&c| is_ph(c)).count();
        if ph_count < 2 {
            continue;
        }
        let pat_seps: Vec<char> = pat.chars().filter(|&c| is_sep(c)).collect();
        let seg_seps: Vec<char> = seg.chars().filter(|&c| is_sep(c)).collect();
        if pat_seps != seg_seps {
            continue;
        }
        let pat_parts: Vec<&str> = pat.split(is_sep).collect();
        let seg_parts: Vec<&str> = seg.split(is_sep).collect();
        if pat_parts.len() != seg_parts.len() {
            continue;
        }
        let has_dot = pat_seps.contains(&'.');
        let all_match = pat_parts.iter().zip(seg_parts.iter()).all(|(p, s)| {
            if p.is_empty() || s.is_empty() {
                return false;
            }
            if p.chars().all(is_ph) {
                let max_len = p.chars().count();
                s.len() <= max_len
                    && if has_dot {
                        s.bytes().all(|b| b.is_ascii_digit())
                    } else {
                        s.bytes().all(|b| b.is_ascii_alphanumeric())
                    }
            } else {
                p.eq_ignore_ascii_case(s)
            }
        });
        if all_match {
            return true;
        }
    }
    false
}

/// Whether a visual `from_image` `quote` structurally defines `seg_text` as an
/// artwork code-and-meaning row, option row, range, or placeholder format
/// (preventing empty or bare-token visual quotes on searchable scheme pages).
fn visual_quote_supports_segment(seg_text: &str, quote: &str, is_first_seg: bool) -> bool {
    segment_quote_is_scheme_row(seg_text, quote, is_first_seg)
        || segment_matches_visual_placeholder(seg_text, quote)
}

/// Whether pre-normalized `norm` explicitly references an external table or
/// sheet (e.g. `SEE TABLE 1`, `TABLE 1`, `SHEET 6`, `SHT 2`).
fn scheme_references_external_table_norm(norm: &str) -> bool {
    if norm.contains("see table") || norm.contains("see sheet") || norm.contains("see sht") {
        return true;
    }
    let toks: Vec<&str> = norm
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':'))
        .filter(|t| !t.is_empty())
        .collect();
    toks.windows(2).any(|w| {
        matches!(w[0], "table" | "sheet" | "sht")
            && w[1].chars().next().is_some_and(|c| c.is_ascii_digit())
    })
}

/// Extract raw text for a set of target pages in a single linear pass over `text`.
fn page_raw_map(text: &str, needed: &BTreeSet<u32>) -> BTreeMap<u32, String> {
    let mut out: BTreeMap<u32, String> = BTreeMap::new();
    let mut cur_page: Option<u32> = None;
    for line in text.lines() {
        if let Some(number) = line
            .trim()
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .and_then(|n| n.trim().parse::<u32>().ok())
        {
            cur_page = needed.contains(&number).then_some(number);
            if let Some(pg) = cur_page {
                out.entry(pg).or_default();
            }
            continue;
        }
        if let Some(pg) = cur_page
            && let Some(buf) = out.get_mut(&pg)
        {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }
    out
}

/// Whether `raw` prints `>= 2` non-marking option code-and-meaning rows
/// (ignoring drawing title-block metadata such as `PHONE:`, `FAX:`, `BY:`).
fn page_has_competing_option_table(raw: &str) -> bool {
    let mut code_rows = 0usize;
    for line in raw.lines() {
        if !is_code_meaning_line(line) {
            continue;
        }
        let norm = normalize_hyphens(line);
        let trimmed = norm.trim();
        let lhs = trimmed
            .find('=')
            .or_else(|| trimmed.find(':'))
            .map_or("", |pos| trimmed[..pos].trim())
            .to_ascii_lowercase();
        if matches!(
            lhs.as_str(),
            "phone"
                | "fax"
                | "tel"
                | "email"
                | "e-mail"
                | "dwg"
                | "by"
                | "title"
                | "material"
                | "finish"
                | "color"
                | "insulator"
                | "terminal"
                | "terminals"
                | "bodies"
                | "body"
                | "sheet"
                | "description"
                | "revision"
                | "decimals"
                | "angles"
        ) {
            continue;
        }
        code_rows += 1;
        if code_rows >= 2 {
            return true;
        }
    }
    false
}

/// Whether `page_tok` prints `>= 2` distinct concrete (non-template) sibling
/// device tokens sharing `part`'s leading prefix (e.g. `B220/A`, `B230/A`, `B240/A`).
fn page_has_competing_sibling_devices(page_tok: &PageTokens, part: &str) -> bool {
    let mut siblings: Vec<String> = Vec::new();
    for w in &page_tok.words {
        if w.len() < 4
            || !has_letter(w)
            || !has_digit(w)
            || is_density_token(w)
            || package_family(w).is_some()
            || !template_literal_chunks_all(w).is_empty()
        {
            continue;
        }
        if shares_part_prefix(w, part) && !siblings.contains(w) {
            siblings.push(w.clone());
            if siblings.len() >= 2 {
                return true;
            }
        }
    }
    false
}

/// Whether `page_tok` is a complete text order-code table listing sibling
/// orderables that refutes `state.part` (so `from_image` must be strictly refused).
fn page_refutes_with_complete_order_table(
    state: &State,
    text: &str,
    page_tok: &PageTokens,
    is_scheme: bool,
) -> bool {
    !is_scheme
        && page_has_complete_order_code_rows(page_tok)
        && number_decision(state, text, page_tok.page)
            .candidates
            .is_empty()
}

/// Cached per-page analysis reused across all `scheme.segments` in
/// `verify_composed_scheme` so multi-segment codes (e.g. 7+ Samtec segments on
/// a dense page) scan each cited page at most once.
struct PageVerifyCache<'a> {
    raw: String,
    raw_norm: String,
    hay_verbatim: Option<String>,
    page_tok: Option<&'a PageTokens>,
    is_scheme: bool,
    has_base_suffix_header: bool,
    refutes: Option<bool>,
    competing_siblings: Option<bool>,
    competing_options: Option<bool>,
    sparse_or_ocr: Option<bool>,
    artwork_only_heading: Option<bool>,
    partial_artwork_scheme: Option<bool>,
    taping_table: Option<Option<TapingCodeTable>>,
    pin_count_widths: Option<Vec<usize>>,
}

impl<'a> PageVerifyCache<'a> {
    fn new(raw: String, page_tok: Option<&'a PageTokens>, part: &str) -> Self {
        let raw_norm = collapse_norm(&raw);
        let hay_verbatim = raw
            .contains('\u{FFFD}')
            .then(|| collapse_norm(&normalize_page_digit_fffd(&raw)));
        let is_scheme = page_tok.is_some_and(|pt| page_has_ordering_scheme(pt, &raw, part));
        let has_base_suffix_header = page_has_base_suffix_header_norm(&raw_norm);
        Self {
            raw,
            raw_norm,
            hay_verbatim,
            page_tok,
            is_scheme,
            has_base_suffix_header,
            refutes: None,
            competing_siblings: None,
            competing_options: None,
            sparse_or_ocr: None,
            artwork_only_heading: None,
            partial_artwork_scheme: None,
            taping_table: None,
            pin_count_widths: None,
        }
    }

    fn hay(&self) -> &str {
        self.hay_verbatim.as_deref().unwrap_or(&self.raw_norm)
    }

    fn refutes(&mut self, state: &State, text: &str) -> bool {
        if let Some(v) = self.refutes {
            return v;
        }
        let v = self.page_tok.is_some_and(|pt| {
            page_refutes_with_complete_order_table(state, text, pt, self.is_scheme)
        });
        self.refutes = Some(v);
        v
    }

    fn competing_siblings(&mut self, part: &str) -> bool {
        if let Some(v) = self.competing_siblings {
            return v;
        }
        let v = self
            .page_tok
            .is_some_and(|pt| page_has_competing_sibling_devices(pt, part));
        self.competing_siblings = Some(v);
        v
    }

    fn competing_options(&mut self) -> bool {
        if let Some(v) = self.competing_options {
            return v;
        }
        let v = page_has_competing_option_table(&self.raw);
        self.competing_options = Some(v);
        v
    }

    fn sparse_for_artwork(&mut self) -> bool {
        if let Some(v) = self.sparse_or_ocr {
            return v;
        }
        let v = !crate::searchable(&self.raw)
            || page_is_header_only_sparse(&self.raw)
            || self
                .page_tok
                .is_some_and(|pt| page_is_sparse_for_artwork(&self.raw, pt));
        self.sparse_or_ocr = Some(v);
        v
    }

    fn artwork_only_heading(&mut self, part: &str) -> bool {
        if let Some(v) = self.artwork_only_heading {
            return v;
        }
        let v = self
            .page_tok
            .is_some_and(|pt| page_has_artwork_only_scheme_heading(&self.raw, pt, part));
        self.artwork_only_heading = Some(v);
        v
    }

    fn partial_artwork_scheme(&mut self) -> bool {
        if let Some(v) = self.partial_artwork_scheme {
            return v;
        }
        let v = page_has_partial_artwork_scheme(&self.raw);
        self.partial_artwork_scheme = Some(v);
        v
    }

    fn taping_table(&mut self) -> Option<&TapingCodeTable> {
        if self.taping_table.is_none() {
            let may_have_taping = self.raw_norm.contains("taping code")
                || self.raw_norm.contains("tape code")
                || self.raw_norm.contains("packing code")
                || self.raw_norm.contains("packaging code");
            self.taping_table = Some(if may_have_taping {
                parse_taping_code_table(&self.raw)
            } else {
                None
            });
        }
        self.taping_table.as_ref().and_then(Option::as_ref)
    }

    fn pin_count_template_widths(&mut self, part: &str) -> &[usize] {
        if self.pin_count_widths.is_none() {
            let mut widths = Vec::new();
            for tok in normalize_hyphens(&self.raw).split_whitespace() {
                if let Some((pref, width)) = template_placeholder_width(tok)
                    && shares_part_prefix(&pref, part)
                    && !widths.contains(&width)
                {
                    widths.push(width);
                }
            }
            self.pin_count_widths = Some(widths);
        }
        self.pin_count_widths.as_deref().unwrap_or(&[])
    }
}

/// Whether `raw` has an ordering-scheme heading whose diagram failed to extract
/// any text legend rows, code templates, or ordering table rows (pure vector /
/// bitmap ordering-scheme diagram beneath a text heading).
fn page_has_artwork_only_scheme_heading(raw: &str, page_tok: &PageTokens, part: &str) -> bool {
    if page_has_complete_order_code_rows(page_tok) || page_has_code_template(raw, part) {
        return false;
    }
    if page_tok.lines.iter().any(|l| l.schema.is_some()) {
        return false;
    }
    let has_code_row = raw.lines().any(is_code_meaning_line);
    if has_code_row {
        return false;
    }
    page_has_ordering_heading_extended(&page_tok.words)
}

/// Consume a leading unsigned decimal (`digits` with optional `.digits`),
/// returning the unconsumed tail slice.
fn parse_unsigned_decimal(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        let dot = i;
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == dot + 1 {
            return None;
        }
    }
    Some(&s[i..])
}

/// Consume an optional sign (`+`, `-`, `–`, `−`) followed by an unsigned decimal.
fn parse_signed_decimal(s: &str) -> Option<&str> {
    let rest = s
        .strip_prefix(['+', '-', '\u{2013}', '\u{2212}'])
        .unwrap_or(s);
    parse_unsigned_decimal(rest)
}

/// Whether `s` begins with `± <num>`.
fn starts_with_pm_decimal(s: &str) -> Option<&str> {
    let rest = s.strip_prefix('±')?.trim_start();
    parse_unsigned_decimal(rest)
}

/// Whether `s` begins with `<signed_num> ~ <signed_num>`.
fn starts_with_tilde_range(s: &str) -> Option<&str> {
    let rest = parse_signed_decimal(s)?.trim_start();
    let rest = rest.strip_prefix('~')?.trim_start();
    parse_signed_decimal(rest)
}

/// Whether `s` begins with `<num> x <num>` (with `x`, `X`, or `×`).
fn starts_with_dim_pair(s: &str) -> Option<&str> {
    let rest = parse_unsigned_decimal(s)?.trim_start();
    let rest = rest.strip_prefix(['x', 'X', '×'])?.trim_start();
    parse_unsigned_decimal(rest)
}

/// Standalone orphaned `± <num>` line (optionally followed only by `ppm` or `%`,
/// never a degree tolerance like `±1°` or mechanical drawing label like `X.X ±0.25`).
fn is_orphan_pm_value(trimmed: &str) -> bool {
    let Some(rest) = starts_with_pm_decimal(trimmed) else {
        return false;
    };
    let tail = rest.trim();
    tail.is_empty() || tail.eq_ignore_ascii_case("ppm") || tail == "%"
}

/// Standalone orphaned `<signed_num> ~ <signed_num>` line (optionally `°C`/`C`).
fn is_orphan_tilde_range(trimmed: &str) -> bool {
    let Some(rest) = starts_with_tilde_range(trimmed) else {
        return false;
    };
    let tail = rest.trim();
    tail.is_empty() || tail.eq_ignore_ascii_case("c") || tail.eq_ignore_ascii_case("°c")
}

/// Standalone orphaned `<num> x <num>` line (optionally `mm`).
fn is_orphan_dim_value(trimmed: &str) -> bool {
    let Some(rest) = starts_with_dim_pair(trimmed) else {
        return false;
    };
    let tail = rest.trim();
    tail.is_empty() || tail.eq_ignore_ascii_case("mm")
}

/// Scan `line` for keyed structured option entries `<CODE> [:|=] <VAL>` (a single
/// extracted PDF line may pack multiple columns such as `A:± 5 A: ± 5`).
fn scan_keyed_structured_options(
    line: &str,
    keyed_pm: &mut usize,
    keyed_rng: &mut usize,
    keyed_dim: &mut usize,
) {
    for (idx, ch) in line.char_indices() {
        if ch != ':' && ch != '=' {
            continue;
        }
        let before = line[..idx].trim_end();
        let key = before
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        let key_core = key.strip_prefix('-').unwrap_or(key);
        if key_core.is_empty()
            || key_core.len() > 3
            || !key_core.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            continue;
        }
        let rhs = line[idx + ch.len_utf8()..].trim_start();
        if starts_with_pm_decimal(rhs).is_some() {
            *keyed_pm += 1;
        } else if starts_with_tilde_range(rhs).is_some() {
            *keyed_rng += 1;
        } else {
            // Optional 1..=3 letter package prefix before `<num>x<num>` (e.g. `P:XD 1.6x1.0size`).
            let dim_start = rhs.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let prefix_len = rhs.len() - dim_start.len();
            if prefix_len <= 3 && starts_with_dim_pair(dim_start.trim_start()).is_some() {
                *keyed_dim += 1;
            }
        }
    }
}

/// Whether `raw` shows objective text-layer evidence of a mixed text+artwork
/// ordering-scheme table where some option-code keys were outlined as vector
/// artwork while sibling rows of the SAME structured option-value shape
/// survived as searchable text:
/// - `>= 2` keyed `<CODE>[:=] ±<num>` entries AND `>= 2` orphaned standalone `±<num>` lines, OR
/// - `>= 2` keyed `<CODE>[:=] <num>~<num>` entries AND `>= 2` orphaned standalone `<num>~<num>` lines, OR
/// - `>= 2` keyed `<CODE>[:=] <num>x<num>` entries AND `>= 2` orphaned standalone `<num>x<num>` lines.
///
/// Intact text-bearing ordering schemes on pages that merely also contain
/// mechanical drawings or title blocks never exhibit paired keyed-vs-orphaned
/// option rows of the same value shape and therefore return `false`.
fn page_has_partial_artwork_scheme(raw: &str) -> bool {
    let mut keyed_pm = 0usize;
    let mut orphan_pm = 0usize;
    let mut keyed_rng = 0usize;
    let mut orphan_rng = 0usize;
    let mut keyed_dim = 0usize;
    let mut orphan_dim = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_orphan_pm_value(trimmed) {
            orphan_pm += 1;
            continue;
        }
        if is_orphan_tilde_range(trimmed) {
            orphan_rng += 1;
            continue;
        }
        if is_orphan_dim_value(trimmed) {
            orphan_dim += 1;
            continue;
        }
        scan_keyed_structured_options(trimmed, &mut keyed_pm, &mut keyed_rng, &mut keyed_dim);
    }

    (keyed_pm >= 2 && orphan_pm >= 2)
        || (keyed_rng >= 2 && orphan_rng >= 2)
        || (keyed_dim >= 2 && orphan_dim >= 2)
}

/// Compact ordering-scheme evidence so `Candidate::evidence` never exceeds
/// `max` (ABI `limits::EVIDENCE`, 8), while keeping concise `<= max` lists
/// intact and preserving document/page and text-vs-visual distinctions.
///
/// 1. Deduplicate identical `(source, reference, page, is_visual, quote)`
///    entries in first-seen order.
/// 2. If still `> max`, group entries by `(source, reference, page, is_visual)`
///    and join distinct quotes with `"; "` (bounded via `crate::pins::cut`).
/// 3. If still `> max` (e.g. a scheme spanning `> max` distinct pages), keep
///    the first `max - 1` entries and summarize the rest into the final slot.
fn compact_scheme_evidence(evidence: Vec<Evidence>, max: usize) -> Vec<Evidence> {
    if max == 0 {
        return Vec::new();
    }
    let mut deduped: Vec<Evidence> = Vec::with_capacity(evidence.len());
    for ev in evidence {
        let is_vis = ev.location.contains("visual review");
        let already = deduped.iter().any(|d| {
            d.source == ev.source
                && d.reference == ev.reference
                && d.page == ev.page
                && d.location.contains("visual review") == is_vis
                && d.quote == ev.quote
        });
        if !already {
            deduped.push(ev);
        }
    }
    if deduped.len() <= max {
        return deduped;
    }

    struct Group {
        source: Source,
        reference: String,
        page: u32,
        is_visual: bool,
        count: usize,
        quotes: Vec<String>,
        first_location: String,
    }
    let mut groups: Vec<Group> = Vec::new();
    for ev in deduped {
        let is_visual = ev.location.contains("visual review");
        if let Some(g) = groups.iter_mut().find(|g| {
            g.source == ev.source
                && g.reference == ev.reference
                && g.page == ev.page
                && g.is_visual == is_visual
        }) {
            g.count += 1;
            if !ev.quote.is_empty() && !g.quotes.iter().any(|q| q == &ev.quote) {
                g.quotes.push(ev.quote);
            }
        } else {
            let quotes = if ev.quote.is_empty() {
                Vec::new()
            } else {
                vec![ev.quote]
            };
            groups.push(Group {
                source: ev.source,
                reference: ev.reference,
                page: ev.page,
                is_visual,
                count: 1,
                quotes,
                first_location: ev.location,
            });
        }
    }
    let mut grouped: Vec<Evidence> = groups
        .into_iter()
        .map(|g| {
            let location = if g.count == 1 {
                crate::pins::cut(g.first_location)
            } else if g.is_visual {
                format!("page_image visual review ({} segments)", g.count)
            } else {
                format!("ordering scheme ({} segments)", g.count)
            };
            let quote = crate::pins::cut(g.quotes.join("; "));
            Evidence {
                source: g.source,
                reference: g.reference,
                page: g.page,
                location,
                quote,
            }
        })
        .collect();
    if grouped.len() <= max {
        return grouped;
    }

    let overflow = grouped.split_off(max - 1);
    let first_ref = overflow[0].reference.clone();
    let first_page = overflow[0].page;
    let first_src = overflow[0].source;
    let any_vis = overflow
        .iter()
        .any(|e| e.location.contains("visual review"));
    let summary_quote = crate::pins::cut(
        overflow
            .iter()
            .map(|e| format!("p.{}: {}", e.page, e.quote))
            .collect::<Vec<_>>()
            .join("; "),
    );
    grouped.push(Evidence {
        source: first_src,
        reference: first_ref,
        page: first_page,
        location: if any_vis {
            format!("page_image visual review (+{} more pages)", overflow.len())
        } else {
            format!("ordering scheme (+{} more pages)", overflow.len())
        },
        quote: summary_quote,
    });
    grouped
}

/// Strictly verify a composed order code derived from a printed ordering scheme:
/// - At least 2 segments (and >= 2 non-separator segments), no empty segment text
///   (or a strictly gated single-code `page_image` reading on artwork/sparse/OCR pages)
/// - Concatenation (with Unicode hyphen normalization) equals the exact requested
///   canonical order code (and any explicitly submitted `value`)
/// - Every cited page has genuine ordering-scheme context (never unrelated prose)
///   or passes strict Case A/B/C artwork gating when `from_image: true`
/// - Every non-separator text segment's `quote` appears verbatim on the cited page
/// - Every non-separator text segment's `text` appears as a printed code token inside `quote`
/// - Any package family or pin count named in a segment quote/meaning does not contradict
///   the drafted package or terminal count
/// - Enforces all fixed template literals via `composed_matches_template_chunks`
/// - Records `by: "composed_from_scheme"` (Settled/High) when 100% text-verified,
///   or `by: "page_image"`, `verified("page_image", false, ...)`, `Confidence::Low`,
///   `Status::Unverified` + `part.number.page_image` flag whenever ANY segment/code
///   uses `from_image`.
fn verify_composed_scheme(state: &mut State, text: &str) -> Vec<Request> {
    let submitted_value = normalize_hyphens(state.custom_mpn.trim());
    let actor = core::mem::take(&mut state.custom_mpn_actor);
    state.custom_mpn.clear();
    let Some(scheme) = state.pending_scheme.take() else {
        return ask(state, "pub-number", Phase::PartNumber);
    };
    let by = crate::respondent(&actor);
    let default_page = if state.ordering_scheme_page > 0 {
        state.ordering_scheme_page
    } else {
        number_page(state)
    };
    let reject = |state: &mut State, why: String| -> Vec<Request> {
        state.note = crate::pins::cut(why);
        if let Some(asked) = state.asking.as_mut() {
            asked.question = crate::pins::cut(format!(
                "Composed order code refused: {} Resubmit valid ordering-scheme segments.",
                state.note
            ));
        }
        ask(state, "pub-number", Phase::PartNumber)
    };

    let is_whole_page_image = scheme.pattern == "page_image"
        && scheme.segments.len() == 1
        && scheme.segments[0].from_image;

    if !is_whole_page_image && scheme.segments.len() < 2 {
        return reject(
            state,
            "at least 2 ordering-scheme segments are required (a single unverified blob is not allowed).".into(),
        );
    }
    let mut non_sep_count = 0usize;
    let mut concatenated = String::new();
    let mut needed_pages: BTreeSet<u32> = BTreeSet::new();
    let mut from_image_pages: BTreeSet<u32> = BTreeSet::new();
    needed_pages.insert(default_page);
    for seg in &scheme.segments {
        let seg_text = normalize_scheme_seg_text(&seg.text);
        if seg_text.is_empty() {
            return reject(
                state,
                "each ordering-scheme segment must have non-empty `text`.".into(),
            );
        }
        if !is_literal_separator(&seg_text) {
            non_sep_count += 1;
        }
        let seg_page = if seg.page > 0 { seg.page } else { default_page };
        needed_pages.insert(seg_page);
        if seg.from_image {
            from_image_pages.insert(seg_page);
        }
        concatenated.push_str(&seg_text);
    }
    if !is_whole_page_image && non_sep_count < 2 {
        return reject(
            state,
            "at least 2 non-separator ordering-scheme segments are required.".into(),
        );
    }
    if !has_digit(&concatenated)
        || is_density_token(&concatenated)
        || package_family(&concatenated).is_some()
    {
        return reject(
            state,
            format!("\"{concatenated}\" is not a valid orderable part number."),
        );
    }
    if !submitted_value.is_empty()
        && !submitted_value.eq_ignore_ascii_case(&concatenated)
        && !collapse_spaces(&submitted_value).eq_ignore_ascii_case(&collapse_spaces(&concatenated))
    {
        return reject(
            state,
            format!(
                "concatenated segments \"{concatenated}\" do not equal submitted value \"{submitted_value}\"."
            ),
        );
    }
    if !matches_requested_order_code(&state.part, &concatenated) {
        return reject(
            state,
            format!(
                "concatenated segments \"{concatenated}\" do not equal the requested order code in \"{}\".",
                state.part
            ),
        );
    }

    let pages = pages_of(text);
    let raw_by_page = page_raw_map(text, &needed_pages);
    let mut page_cache: BTreeMap<u32, PageVerifyCache<'_>> = BTreeMap::new();
    for (pg, raw) in raw_by_page {
        let page_tok = pages.iter().find(|p| p.page == pg);
        page_cache.insert(pg, PageVerifyCache::new(raw, page_tok, &state.part));
    }

    let default_is_scheme = page_cache.get(&default_page).is_some_and(|c| c.is_scheme);
    let default_refutes = if !from_image_pages.is_empty() {
        page_cache
            .get_mut(&default_page)
            .is_some_and(|c| c.refutes(state, text))
    } else {
        false
    };
    let ordering_templates: Vec<(String, String)> = page_cache
        .get(&default_page)
        .map_or_else(Vec::new, |c| page_templates(&c.raw, &state.part));
    let default_has_coil_rule = default_is_scheme
        && page_cache
            .get(&default_page)
            .is_some_and(|c| scheme_has_rated_coil_rule_norm(&c.raw_norm));
    let default_references_external_table = default_is_scheme
        && page_cache
            .get(&default_page)
            .is_some_and(|c| scheme_references_external_table_norm(&c.raw_norm));
    let default_allows_cross_page = default_is_scheme
        && needed_pages.len() > 1
        && page_cache.get(&default_page).is_some_and(|c| {
            let norm = c.raw_norm.as_str();
            !ordering_templates.is_empty()
                || page_has_code_template(&c.raw, &state.part)
                || norm.contains("ordering information (example)")
                || norm.contains("type number")
                || norm.contains("see table")
                || norm.contains("electrical characteristics")
                || norm.contains("coil data")
                || norm.contains("coil ratings")
                || norm.contains("add the rated coil voltage")
                || norm.contains("specify the rated coil voltage")
                || norm.contains("contact specification")
                || norm.contains("table ")
                || norm.contains("page ")
        });
    let concat_low = normalize_hyphens(&concatenated).to_lowercase();
    let drafted_pkg = drafted_package_family(state);
    let mut derivation: Vec<SchemeDerivation> = Vec::new();
    let mut evidence: Vec<Evidence> = Vec::new();
    let mut seg_labels: Vec<String> = Vec::new();
    let mut seg_template_checks: Vec<(String, Vec<Vec<String>>)> = Vec::new();
    let mut verified_on_scheme_page = 0usize;
    let mut text_verified_non_sep = 0usize;
    let mut any_from_image = false;
    let mut any_case_c_from_image = false;
    let mut used_grid_fixed_box = false;
    let mut non_grid_option_verified = 0usize;

    let mut non_sep_seen = 0usize;
    for seg in &scheme.segments {
        let seg_text = normalize_scheme_seg_text(&seg.text);
        let seg_page = if seg.page > 0 { seg.page } else { default_page };

        // Strictly gated page-image segment / whole-code reading (G4 / H2 / H4).
        if seg.from_image {
            if default_refutes {
                return reject(
                    state,
                    format!(
                        "page {default_page} has a complete text order-code table refuting \"{}\"; page-image fallback is not allowed.",
                        state.part
                    ),
                );
            }
            let Some(cache) = page_cache.get_mut(&seg_page) else {
                return reject(
                    state,
                    format!("cited page {seg_page} was not read for page-image verification."),
                );
            };
            if cache.refutes(state, text) {
                return reject(
                    state,
                    format!(
                        "page {seg_page} has a complete text order-code table refuting \"{}\"; page-image fallback is not allowed.",
                        state.part
                    ),
                );
            }
            let competing_siblings = cache.competing_siblings(&state.part);
            let competing_options = cache.competing_options();
            let case_a = !competing_siblings && cache.sparse_for_artwork();
            let case_b = cache.raw.contains('\u{FFFD}');
            let case_c_cross_page_table = default_references_external_table
                && seg_page != default_page
                && !competing_siblings
                && !competing_options;
            let quote_trim = seg.quote.trim();
            let quote_in_text_layer = !quote_trim.is_empty()
                && (quote_verbatim_on_page_norm(cache.hay(), quote_trim)
                    || (cache.is_scheme
                        && line_contains_spaced_code(&cache.raw, quote_trim).is_some()));
            let is_first_seg = non_sep_seen == 0;
            let partial_artwork_scheme = cache.partial_artwork_scheme();
            // Per-quote `from_image` on a mixed text+artwork ordering-scheme page (H4):
            // allowed ONLY when the page's ordering-scheme text layer itself shows
            // objective missing/outlined option rows (`partial_artwork_scheme`), the
            // exact visual quote is absent from the text layer, the page does not
            // list competing sibling devices, and the visual quote structurally
            // defines `seg_text` (or `seg_text` is a separator).
            // Always recorded strictly as `page_image` / `ok: false` / `Status::Unverified`.
            let case_c_missing_quote = !is_whole_page_image
                && default_is_scheme
                && cache.is_scheme
                && partial_artwork_scheme
                && !competing_siblings
                && !quote_in_text_layer
                && (is_literal_separator(&seg_text)
                    || (!quote_trim.is_empty()
                        && visual_quote_supports_segment(&seg_text, quote_trim, is_first_seg)));
            let case_c = !is_whole_page_image
                && default_is_scheme
                && (case_a
                    || case_b
                    || cache.artwork_only_heading(&state.part)
                    || case_c_cross_page_table
                    || case_c_missing_quote);
            if !case_a && !case_b && !case_c {
                if !is_whole_page_image
                    && default_is_scheme
                    && cache.is_scheme
                    && !competing_siblings
                    && quote_in_text_layer
                {
                    return reject(
                        state,
                        format!(
                            "quote \"{quote_trim}\" for segment \"{seg_text}\" is already printed in page {seg_page}'s text layer; submit it without `from_image: true` for text verification."
                        ),
                    );
                }
                if !is_whole_page_image
                    && default_is_scheme
                    && cache.is_scheme
                    && partial_artwork_scheme
                    && !competing_siblings
                    && !is_literal_separator(&seg_text)
                    && (quote_trim.is_empty()
                        || !visual_quote_supports_segment(&seg_text, quote_trim, is_first_seg))
                {
                    return reject(
                        state,
                        format!(
                            "page-image segment \"{seg_text}\" on scheme page {seg_page} requires a visual `quote` of the artwork option row or format pattern defining \"{seg_text}\"."
                        ),
                    );
                }
                return reject(
                    state,
                    format!(
                        "page {seg_page} has searchable non-sparse text without artwork/OCR evidence; cannot accept unverified `from_image` segment \"{seg_text}\"."
                    ),
                );
            }
            if !case_a && !case_b && case_c {
                any_case_c_from_image = true;
            }
            let check_str = if !quote_trim.is_empty() {
                quote_trim
            } else {
                seg.meaning.trim()
            };
            let (q_pkg, q_pins) = extract_quote_package_and_pins(check_str);
            if let (Some(want_fam), Some(got_fam)) = (drafted_pkg, q_pkg)
                && got_fam != want_fam
            {
                return reject(
                    state,
                    format!(
                        "segment \"{seg_text}\" visual note \"{check_str}\" names package {got_fam}, contradicting drafted package {want_fam}."
                    ),
                );
            }
            if state.terminals > 0
                && !q_pins.is_empty()
                && !q_pins.iter().any(|&n| pin_count_compatible(state, n))
            {
                return reject(
                    state,
                    format!(
                        "segment \"{seg_text}\" visual note \"{check_str}\" names {:?}-pin package, contradicting drafted {}-pin package.",
                        q_pins, state.terminals
                    ),
                );
            }
            if !is_literal_separator(&seg_text) {
                non_sep_seen += 1;
            }
            any_from_image = true;
            let visual_quote = if !quote_trim.is_empty() {
                quote_trim.to_string()
            } else if !seg.meaning.trim().is_empty() {
                seg.meaning.trim().to_string()
            } else {
                seg_text.clone()
            };
            derivation.push(SchemeDerivation {
                segment: seg_text.clone(),
                quote: visual_quote.clone(),
                page: seg_page,
            });
            evidence.push(on_page(
                state,
                seg_page,
                &format!("page_image visual review segment \"{seg_text}\""),
                &visual_quote,
            ));
            seg_labels.push(seg_text);
            continue;
        }

        let Some(cache) = page_cache.get_mut(&seg_page) else {
            return reject(
                state,
                format!("cited ordering-scheme page {seg_page} was not read."),
            );
        };
        if cache.page_tok.is_none() {
            return reject(
                state,
                format!("cited ordering-scheme page {seg_page} was not read."),
            );
        }
        let seg_page_is_scheme = cache.is_scheme;
        let cross_page_allowed =
            !seg_page_is_scheme && seg_page != default_page && default_allows_cross_page;
        // H2: Text fragment on the SAME sparse/artwork or OCR-corrupted page paired
        // with a `from_image: true` artwork segment (e.g. `APA-102` artwork + `-256`
        // text below it). Verbatim text + token checks still apply, and the overall
        // code is recorded strictly as `page_image` / `ok: false` / `Status::Unverified`.
        let sparse_artwork_text_piece = !seg_page_is_scheme
            && from_image_pages.contains(&seg_page)
            && !default_refutes
            && !cache.refutes(state, text)
            && !cache.competing_siblings(&state.part)
            && (cache.sparse_for_artwork()
                || (cache.raw.contains('\u{FFFD}')
                    && !cache
                        .page_tok
                        .is_some_and(page_has_complete_order_code_rows)));
        if !seg_page_is_scheme && !cross_page_allowed && !sparse_artwork_text_piece {
            return reject(
                state,
                format!(
                    "page {seg_page} lists complete order codes or prose rather than an ordering scheme; cannot compose an unlisted order code there."
                ),
            );
        }
        if is_literal_separator(&seg_text) {
            if !seg.quote.trim().is_empty() {
                let verbatim = quote_verbatim_on_page_norm(cache.hay(), &seg.quote)
                    || (seg_page_is_scheme
                        && line_contains_spaced_code(&cache.raw, seg.quote.trim()).is_some());
                if !verbatim {
                    return reject(
                        state,
                        format!(
                            "separator quote \"{}\" is not printed verbatim on page {seg_page}.",
                            seg.quote
                        ),
                    );
                }
                if !normalize_hyphens(&seg.quote).contains(&seg_text) {
                    return reject(
                        state,
                        format!(
                            "separator \"{seg_text}\" is not present in its quote \"{}\".",
                            seg.quote
                        ),
                    );
                }
            } else if !cache.raw_norm.contains(&seg_text) {
                return reject(
                    state,
                    format!(
                        "separator \"{seg_text}\" does not appear on ordering-scheme page {seg_page}."
                    ),
                );
            }
            seg_labels.push(seg_text);
            continue;
        }
        let is_first_seg = non_sep_seen == 0;
        non_sep_seen += 1;
        let quote_trim = seg.quote.trim();
        if quote_trim.is_empty() {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" must cite a verbatim `quote` from page {seg_page}."
                ),
            );
        }
        let quote_printed = quote_verbatim_on_page_norm(cache.hay(), quote_trim)
            || (seg_page_is_scheme && line_contains_spaced_code(&cache.raw, quote_trim).is_some());
        if !quote_printed {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" quote \"{quote_trim}\" is not printed verbatim at word boundaries on page {seg_page}."
                ),
            );
        }
        // Vishay `ORDERING INFORMATION (Example)`: allow a non-leading suffix
        // starting with `-` or `/` (e.g. `-E3/54`, `-E3/61T`, `-E3/52`) when
        // `quote` starts with an exemplar order code sharing >= 2 leading
        // alphanumeric chars with `state.part` and ending with `seg_text`.
        let exemplar_suffix_ok = seg_page_is_scheme
            && !is_first_seg
            && cache.raw_norm.contains("ordering information (example)")
            && (seg_text.starts_with('-') || seg_text.starts_with('/'))
            && seg_text.len() >= 2
            && quote_trim.split_whitespace().next().is_some_and(|tok0| {
                let t0 = normalize_hyphens(
                    tok0.trim_matches(|c: char| {
                        matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|')
                    })
                    .trim_end_matches(is_trailing_footnote_mark),
                );
                has_letter(&t0)
                    && has_digit(&t0)
                    && shares_part_prefix(&t0, &state.part)
                    && t0.to_lowercase().ends_with(&seg_text.to_lowercase())
                    && t0.len() > seg_text.len()
            });
        // Bucket 4: OMRON rated coil voltage (`DC<N>` / `AC<N>` from `<N> VDC`/`<N> VAC`).
        let rated_coil_ok = !is_first_seg
            && (default_has_coil_rule
                || (seg_page_is_scheme && scheme_has_rated_coil_rule_norm(&cache.raw_norm)))
            && rated_coil_voltage_segment_ok(&seg_text, quote_trim);
        // Bucket 5: Customer-specified frequency / load capacitance / ESR.
        let customer_spec_ok = seg_page_is_scheme
            && !is_first_seg
            && customer_specified_segment_ok(&seg_text, quote_trim, &cache.raw, text);
        // Bucket 3: Base Part Number + adjacent hyphen-prefixed suffix row (`PSM712 -LF -T7`).
        let base_suffix_ok = seg_page_is_scheme
            && cache.has_base_suffix_header
            && base_suffix_scheme_row_ok(&seg_text, quote_trim, &state.part);
        // H5: Horizontal `Part No.` + `Taping code` table row binding base + taping
        // suffix in two cells of the SAME row (e.g. ROHM `DTC123JKA ... T146 ... E42`).
        let matched_taping_row_raw: Option<String> = if seg_page_is_scheme {
            let quote_norm = collapse_norm(quote_trim);
            cache
                .taping_table()
                .and_then(|tbl| taping_code_row_match(tbl, &seg_text, &quote_norm, &concat_low))
                .map(|r| r.raw_line.clone())
        } else {
            None
        };
        let taping_table_ok = matched_taping_row_raw.is_some();
        // Bucket 6: Fixed box on the grid line directly under `"ordering grid"`.
        let grid_fixed_box_ok = seg_page_is_scheme
            && !is_first_seg
            && cache.raw_norm.contains("ordering grid")
            && ordering_grid_fixed_box_ok(&seg_text, quote_trim, &cache.raw, &concatenated);

        if !exemplar_suffix_ok
            && !rated_coil_ok
            && !customer_spec_ok
            && !base_suffix_ok
            && !taping_table_ok
            && !grid_fixed_box_ok
            && !segment_token_in_quote_with_templates(&seg_text, quote_trim, &ordering_templates)
        {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" does not appear as a printed code token inside quote \"{quote_trim}\"."
                ),
            );
        }
        // Connector positions/pin-count code on a scheme page with a matching-width
        // placeholder template (e.g. NorComp `182-YYY-113R531` with `009` on a 9-pin part).
        let pin_count_scheme_ok = seg_page_is_scheme
            && (2..=3).contains(&seg_text.len())
            && is_pure_digits(&seg_text)
            && state.terminals > 0
            && seg_text
                .parse::<u32>()
                .ok()
                .is_some_and(|n| pin_count_compatible(state, n))
            && (cache.raw_norm.contains("positions")
                || cache.raw_norm.contains("no. of pins")
                || cache.raw_norm.contains("pin count")
                || cache.raw_norm.contains("contacts"))
            && cache
                .pin_count_template_widths(&state.part)
                .contains(&seg_text.len());
        let standard_row_ok = exemplar_suffix_ok
            || rated_coil_ok
            || customer_spec_ok
            || base_suffix_ok
            || taping_table_ok
            || sparse_artwork_text_piece
            || pin_count_scheme_ok
            || (seg_page_is_scheme
                && segment_quote_is_scheme_row(&seg_text, quote_trim, is_first_seg))
            || (cross_page_allowed
                && is_cross_page_device_or_param_row(
                    &seg_text,
                    quote_trim,
                    &cache.raw,
                    &ordering_templates,
                ))
            || (seg_page_is_scheme
                && !ordering_templates.is_empty()
                && quote_has_device_token_match(&seg_text, quote_trim, &ordering_templates));
        if !standard_row_ok && !grid_fixed_box_ok {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" quote \"{quote_trim}\" must come from a printed code-and-meaning row or option column."
                ),
            );
        }
        if !standard_row_ok && grid_fixed_box_ok {
            used_grid_fixed_box = true;
        } else if !is_first_seg {
            non_grid_option_verified += 1;
        }
        let pkg_check_quote = matched_taping_row_raw.as_deref().unwrap_or(quote_trim);
        let (q_pkg, q_pins) = extract_quote_package_and_pins(pkg_check_quote);
        if let (Some(want_fam), Some(got_fam)) = (drafted_pkg, q_pkg)
            && got_fam != want_fam
        {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" quote \"{quote_trim}\" names package {got_fam}, contradicting drafted package {want_fam}."
                ),
            );
        }
        if state.terminals > 0
            && !q_pins.is_empty()
            && !q_pins.iter().any(|&n| pin_count_compatible(state, n))
        {
            return reject(
                state,
                format!(
                    "segment \"{seg_text}\" quote \"{quote_trim}\" names {:?}-pin package, contradicting drafted {}-pin package.",
                    q_pins, state.terminals
                ),
            );
        }
        if seg_page_is_scheme {
            let quote_norm = normalize_hyphens(quote_trim);
            let quote_trimmed = quote_norm.trim();
            let seg_low = seg_text.to_lowercase();
            let independent_scheme_row = line_is_scheme_row(&seg_low, quote_trimmed)
                || (quote_trimmed.contains('\n')
                    && quote_trimmed
                        .lines()
                        .any(|l| line_is_scheme_row(&seg_low, l.trim())));
            if !independent_scheme_row {
                let matched_tmpls = matched_template_tokens_in_quote(&seg_low, quote_trim, true);
                if !matched_tmpls.is_empty() {
                    seg_template_checks.push((seg_text.clone(), matched_tmpls));
                }
            }
            verified_on_scheme_page += 1;
        }
        text_verified_non_sep += 1;
        derivation.push(SchemeDerivation {
            segment: seg_text.clone(),
            quote: quote_trim.to_string(),
            page: seg_page,
        });
        evidence.push(on_page(
            state,
            seg_page,
            &format!("ordering scheme segment \"{seg_text}\""),
            quote_trim,
        ));
        seg_labels.push(seg_text);
    }
    if used_grid_fixed_box && non_grid_option_verified == 0 {
        return reject(
            state,
            "ordering grid fixed-box tokens require other option tokens to have verified code-and-meaning rows.".into(),
        );
    }
    if any_case_c_from_image && text_verified_non_sep == 0 {
        return reject(
            state,
            "partial-scheme `from_image` fallback requires at least one text-verified segment on the scheme page.".into(),
        );
    }
    if !any_from_image && verified_on_scheme_page == 0 {
        return reject(
            state,
            format!(
                "at least one segment must be verified directly on ordering-scheme page {default_page}."
            ),
        );
    }
    for (seg_txt, tmpls) in &seg_template_checks {
        if !tmpls
            .iter()
            .any(|chunks| composed_matches_template_chunks(&concat_low, chunks))
        {
            return reject(
                state,
                format!(
                    "composed order code \"{concatenated}\" omits mandatory fixed characters required by the ordering template cited for segment \"{seg_txt}\"."
                ),
            );
        }
    }
    if any_from_image {
        let ordering_template_chunks: Vec<Vec<String>> = page_cache
            .get(&default_page)
            .map_or_else(Vec::new, |c| page_template_chunks(&c.raw, &state.part));
        if !ordering_template_chunks.is_empty()
            && !ordering_template_chunks
                .iter()
                .any(|chunks| composed_matches_template_chunks(&concat_low, chunks))
        {
            return reject(
                state,
                format!(
                    "page-image order code \"{concatenated}\" omits mandatory fixed characters required by the printed ordering template on page {default_page}."
                ),
            );
        }
    }

    let requested_pn = normalize_hyphens(crate::part_number(&state.part));
    let canonical = if !submitted_value.is_empty() {
        if requested_pn.contains(char::is_whitespace)
            && collapse_spaces(&submitted_value)
                .eq_ignore_ascii_case(&collapse_spaces(&requested_pn))
        {
            requested_pn
        } else {
            submitted_value
        }
    } else if requested_pn.contains(char::is_whitespace)
        && collapse_spaces(&concatenated).eq_ignore_ascii_case(&collapse_spaces(&requested_pn))
    {
        requested_pn
    } else {
        concatenated
    };
    let deriv_summary = crate::pins::cut(
        derivation
            .iter()
            .map(|d| format!("{}(p.{})", d.segment, d.page))
            .collect::<Vec<_>>()
            .join(" + "),
    );
    let asked = state.asking.take().unwrap_or_else(|| Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "Which words of \"{}\" are the manufacturer's part number?",
            state.part
        )),
        candidates: Vec::new(),
        answer: None,
        status: Status::Person,
    });
    let mut settled = if any_from_image {
        state.flag(
            "part.number.page_image",
            None,
            format!(
                "Order code \"{canonical}\" relies on unverified page-image reading on page {default_page}; confirm visually against the datasheet."
            ),
        );
        decision(
            &asked.id,
            &asked.kind,
            asked.question,
            answer(
                &canonical,
                "page_image",
                crate::pins::cut(format!(
                    "Read from page image on page {default_page} (submitted by {}): {} = {canonical}; unverified visual reading requires confirmation.",
                    crate::actor_phrase(by),
                    seg_labels.join(" + ")
                )),
                vec![verified(
                    "page_image",
                    false,
                    "read_from_page_image; unverified visual reading requires confirmation",
                )],
                Confidence::Low,
            ),
            Status::Unverified,
        )
    } else {
        decision(
            &asked.id,
            &asked.kind,
            asked.question,
            answer(
                &canonical,
                "composed_from_scheme",
                crate::pins::cut(format!(
                    "Composed from printed ordering scheme on page {default_page} (submitted by {}): {} = {canonical}.",
                    crate::actor_phrase(by),
                    seg_labels.join(" + ")
                )),
                vec![verified("composed-from-scheme", true, &deriv_summary)],
                Confidence::High,
            ),
            Status::Settled,
        )
    };
    let evidence = compact_scheme_evidence(evidence, crate::limits::EVIDENCE);
    settled.candidates = asked.candidates;
    settled.candidates.retain(|c| c.value != canonical);
    settled.candidates.push(Candidate {
        value: canonical.clone(),
        title: crate::pins::cut(if any_from_image {
            format!("{canonical}, read from page image on page {default_page} (unverified)")
        } else {
            format!("{canonical}, composed from ordering scheme on page {default_page}")
        }),
        evidence,
    });
    state.mpn = canonical;
    state.mpn_derivation = derivation;
    state.mpn_source.clear();
    state.note.clear();
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(ask(state, "pub-reread", Phase::Manufacturer));
    requests
}

/// Extract ordering-page placeholder template `(prefix, suffix)` pairs from
/// `raw` that share >= 2 leading alphanumeric chars with `part`.
fn page_templates(raw: &str, part: &str) -> Vec<(String, String)> {
    let norm = normalize_hyphens(raw);
    let mut out = Vec::new();
    for tok in norm.split_whitespace() {
        for pair in template_literal_parts_all(tok) {
            if shares_part_prefix(&pair.0, part) && !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

/// Extract ordering-page multi-placeholder template literal chunk lists from
/// `raw` that share >= 2 leading alphanumeric chars with `part`.
fn page_template_chunks(raw: &str, part: &str) -> Vec<Vec<String>> {
    let norm = normalize_hyphens(raw);
    let mut out = Vec::new();
    for tok in norm.split_whitespace() {
        for chunks in template_literal_chunks_all(tok) {
            if chunks.first().is_some_and(|p| shares_part_prefix(p, part)) && !out.contains(&chunks)
            {
                out.push(chunks);
            }
        }
    }
    out
}

/// Whether `quote` begins at the start of some line on `page_raw` (modulo
/// Unicode hyphen and whitespace normalization), preventing mid-row numeric
/// slices like `"28 35 42 V"` from posing as column-0 coil codes.
fn quote_starts_line_on_page(page_raw: &str, quote: &str) -> bool {
    let q_norm = collapse_norm(quote);
    if q_norm.is_empty() {
        return false;
    }
    page_raw
        .lines()
        .any(|line| collapse_norm(line).starts_with(&q_norm))
}

/// Whether any alphanumeric device-name token in `quote` expands via
/// `expand_device_token` to `seg` OR yields an exact placeholder fill matching
/// `seg` against `templates` (Case B: device-name column-header row or
/// standalone device token, e.g. `Characteristic Symbol B220/A B230/A B240/A`
/// or `B240/A`).
fn quote_has_device_token_match(
    seg_text: &str,
    quote: &str,
    templates: &[(String, String)],
) -> bool {
    let seg = normalize_hyphens(seg_text.trim()).to_lowercase();
    let norm = normalize_hyphens(quote);
    let trimmed = norm.trim();
    if seg.is_empty() || trimmed.is_empty() {
        return false;
    }
    let toks: Vec<&str> = trimmed.split_whitespace().collect();
    let words_low: Vec<String> = toks.iter().map(|t| word(t)).collect();
    if is_prose_header_line(&words_low) {
        return false;
    }
    toks.iter().any(|tok| {
        expand_device_token(tok).iter().any(|e| e == &seg)
            || extract_template_fills(tok, templates)
                .iter()
                .any(|f| f == &seg)
    })
}

/// Whether `quote` on a non-ordering page is a genuine base-device or
/// column-0 coil/device row rather than prose or non-col-0 parameter numbers:
/// - **Case A (Column-0 device/coil row):** `toks[0]` (with at least 1 digit in
///   `toks[1..]`) matches `seg` directly (with line-start verification when
///   `seg` is pure digits so mid-row slices like `28 35 42 V` are refused), OR
///   `toks[0]` is an alphanumeric device-name token whose `expand_device_token`
///   matches `seg` (`SMBJ22(C)A` -> `SMBJ22A`/`SMBJ22CA`/`SMBJ22`), OR `seg`
///   is the exact placeholder fill extracted from `toks[0]` against an
///   ordering-page template (`SMBJ22(C)A` vs `SMBJXXX(C)A-13-F` -> `"22"`).
/// - **Case B (Device-name column-header row or standalone device token):**
///   any alphanumeric device-name token in `quote` whose `expand_device_token`
///   or extracted template fill equals `seg` (`B240/A` -> `"b240a"` or `"40"`).
///
/// Never accepts a pure number or 2-letter marking from non-col-0 positions of
/// a parameter/rating row (`VR(RMS) 14 21 28 35 42 V`, `SMBJ5.0(C)A ... 800 9.2 65.2 AE KE`, `2.7 5 5.5 V`).
fn is_cross_page_device_or_param_row(
    seg_text: &str,
    quote: &str,
    page_raw: &str,
    templates: &[(String, String)],
) -> bool {
    let seg = normalize_hyphens(seg_text.trim()).to_lowercase();
    let norm = normalize_hyphens(quote);
    let trimmed = norm.trim();
    if seg.is_empty() || trimmed.is_empty() {
        return false;
    }
    let toks: Vec<&str> = trimmed.split_whitespace().collect();
    if toks.is_empty() {
        return false;
    }
    // Reject prose sentences.
    let words_low: Vec<String> = toks.iter().map(|t| word(t)).collect();
    if is_prose_header_line(&words_low) {
        return false;
    }
    // Case A: Column-0 device/coil row (`toks[1..]` has >= 1 digit).
    if toks.len() >= 2 && toks[1..].iter().any(|t| has_digit(t)) {
        let first_low = toks[0]
            .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'))
            .trim_end_matches(is_trailing_footnote_mark)
            .to_lowercase();
        if first_low == seg
            && (has_letter(&seg)
                || page_raw.is_empty()
                || quote_starts_line_on_page(page_raw, quote))
        {
            return true;
        }
        // Selection-guide column-0 placeholder template prefix (e.g. `6500-F00xx 1.0 7.0 —`).
        if (page_raw.is_empty() || quote_starts_line_on_page(page_raw, quote))
            && template_literal_parts_all(toks[0])
                .into_iter()
                .any(|(pref, _)| {
                    let pref_trim = pref.trim_end_matches('-');
                    pref_trim.len() >= 4
                        && has_digit(pref_trim)
                        && (has_letter(pref_trim) || pref_trim.contains('-'))
                        && (pref == seg || pref_trim == seg)
                })
        {
            return true;
        }
        if expand_device_token(toks[0]).iter().any(|e| e == &seg)
            || extract_template_fills(toks[0], templates)
                .iter()
                .any(|f| f == &seg)
        {
            return true;
        }
    }
    // Case B: Device-name column-header row or standalone device token.
    toks.iter().any(|tok| {
        expand_device_token(tok).iter().any(|e| e == &seg)
            || extract_template_fills(tok, templates)
                .iter()
                .any(|f| f == &seg)
    })
}

/// Strictly verify an exact printed order code submitted directly on `pub-number`
/// even when candidate heuristics did not list it: must appear on the ordering
/// page as a verified identity (never a marking, density, package, or non-printed
/// string) and must not conflict with the drafted package or pin count.
fn verify_custom_mpn(state: &mut State, text: &str) -> Vec<Request> {
    let submitted = normalize_hyphens(state.custom_mpn.trim());
    let actor = core::mem::take(&mut state.custom_mpn_actor);
    state.custom_mpn.clear();
    let by = crate::respondent(&actor);
    let page = number_page(state);
    let words: Vec<&str> = submitted.split_whitespace().collect();
    if submitted.is_empty()
        || !has_digit(&submitted)
        || is_density_token(&submitted)
        || (words.len() == 1 && package_family(&submitted).is_some())
    {
        return ask(state, "pub-number", Phase::PartNumber);
    }
    let pages = pages_of(text);
    let runs = printed_runs_quoted(&words, &pages, &[page]);
    let drafted_pkg = drafted_package_family(state);
    let exact = runs.into_iter().find(|m| {
        let pkg_compatible = m.identity_packages.is_empty()
            || m.identity_packages
                .iter()
                .any(|&(rp, rn)| package_conflict_detail(state, drafted_pkg, rp, rn).is_none());
        m.status == MatchStatus::Verified
            && normalize_hyphens(&m.value).eq_ignore_ascii_case(&submitted)
            && pkg_compatible
    });
    let Some(matched) = exact else {
        return ask(state, "pub-number", Phase::PartNumber);
    };
    let canonical = normalize_hyphens(&matched.value);
    let asked = state.asking.take().unwrap_or_else(|| Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "Which words of \"{}\" are the manufacturer's part number?",
            state.part
        )),
        candidates: Vec::new(),
        answer: None,
        status: Status::Person,
    });
    let mut settled = decision(
        &asked.id,
        &asked.kind,
        asked.question,
        answer(
            &canonical,
            by,
            format!(
                "Chosen by {}; verified printed on page {} of {}.",
                crate::actor_phrase(by),
                matched.page,
                state.pages.ordering_doc()
            ),
            vec![verified("printed-on-page", true, "")],
            Confidence::High,
        ),
        Status::Settled,
    );
    settled.candidates = asked.candidates;
    settled.candidates.push(Candidate {
        value: canonical.clone(),
        title: crate::pins::cut(format!("{canonical}, as page {} prints it", matched.page)),
        evidence: vec![on_page(
            state,
            matched.page,
            "ordering table",
            &matched.quote,
        )],
    });
    state.mpn = canonical;
    state.mpn_source.clear();
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(ask(state, "pub-reread", Phase::Manufacturer));
    requests
}

/// The person's or agent's choice on one of this step's cards.
#[cfg(test)]
pub fn answered(state: &mut State, what: &str, values: &str) -> Vec<Request> {
    answered_by(state, what, values, "person")
}

pub fn answered_by(state: &mut State, what: &str, values: &str, actor: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct EarlyFields {
        #[serde(default)]
        ordering: String,
    }
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Chosen {
        #[serde(default)]
        value: String,
        #[serde(default)]
        scheme: Option<ComposedScheme>,
        #[serde(default)]
        segments: Vec<SchemeSegment>,
        #[serde(default)]
        from_image: bool,
        #[serde(default)]
        page: u32,
        #[serde(default)]
        quote: String,
        #[serde(default)]
        fields: EarlyFields,
    }
    let chosen: Chosen = decode!(state, values, "the respondent's answer");
    let Some(asked) = state.asking.clone() else {
        return Vec::new();
    };
    let by = crate::respondent(actor);
    if what == "pub-ordering-early" {
        let raw_page = if !chosen.fields.ordering.trim().is_empty() {
            chosen.fields.ordering.trim()
        } else {
            chosen.value.trim()
        };
        if raw_page.eq_ignore_ascii_case("stop") {
            let mut settled = asked;
            settled.answer = Some(answer(
                "stop",
                by,
                format!(
                    "Stopped early by {} after ordering-page admissibility check.",
                    crate::actor_phrase(by)
                ),
                Vec::new(),
                Confidence::High,
            ));
            settled.status = Status::Settled;
            state.asking = None;
            let mut requests = vec![Request::Record {
                decisions: vec![settled],
            }];
            requests.extend(unpublished(
                state,
                &format!(
                    "stopped early: neither \"{}\" nor an ordering scheme was found on page {}",
                    state.part, state.pages.ordering
                ),
            ));
            return requests;
        }
        if raw_page.eq_ignore_ascii_case("continue") {
            let mut settled = asked;
            settled.answer = Some(answer(
                "continue",
                by,
                format!(
                    "{} chose to continue despite missing order code / scheme on page {}.",
                    crate::actor_phrase(by),
                    state.pages.ordering
                ),
                Vec::new(),
                Confidence::Low,
            ));
            settled.status = Status::Settled;
            state.asking = None;
            state.flag(
                "ordering.early_admissibility",
                None,
                format!(
                    "Cited ordering page {} did not show \"{}\" or an ordering scheme; continuing.",
                    state.pages.ordering, state.part
                ),
            );
            state.attempt = 1;
            state.note.clear();
            let mut requests = vec![Request::Record {
                decisions: vec![settled],
            }];
            requests.extend(ask(state, "package", Phase::Package));
            return requests;
        }
        let ord_doc = state.pages.ordering_doc().to_string();
        let max_page = state
            .sheets
            .iter()
            .find(|s| s.title == ord_doc)
            .or_else(|| state.sheets.first())
            .map_or(0, |s| s.pages);
        if let Ok(new_page) = raw_page.parse::<u32>()
            && new_page > 0
            && (max_page == 0 || new_page <= max_page)
        {
            state.pages.ordering = new_page;
            state.page_revisions = state.page_revisions.saturating_add(1);
            state.asking = None;
            let revised = decision(
                "pages/revise",
                crate::KIND_PAGES,
                format!(
                    "Which page of {ord_doc} holds the ordering information of {}?",
                    state.part
                ),
                answer(
                    &new_page.to_string(),
                    by,
                    format!(
                        "Ordering page revised by {} to page {} of {ord_doc}.",
                        crate::actor_phrase(by),
                        new_page
                    ),
                    vec![verified("page-in-document", true, "")],
                    Confidence::Medium,
                ),
                Status::Settled,
            );
            let mut requests = vec![Request::Record {
                decisions: vec![revised],
            }];
            state.early_ordering_invalid = 0;
            let next_read = if state.pages.has_separate_ordering_doc() {
                "read-ordering"
            } else {
                "read"
            };
            requests.extend(ask(state, next_read, Phase::Reading));
            return requests;
        }
        state.early_ordering_invalid = state.early_ordering_invalid.saturating_add(1);
        if state.early_ordering_invalid >= 2 {
            state.asking = None;
            return unpublished(
                state,
                &format!(
                    "stopped early: neither \"{}\" nor an ordering scheme was found on page {}",
                    state.part, state.pages.ordering
                ),
            );
        }
        return ask(state, "pub-ordering-early", Phase::Reading);
    }
    let chosen_norm = normalize_hyphens(chosen.value.trim());
    // Composed ordering-scheme submission on `pub-number` (either `scheme.segments`
    // or top-level `segments`) always goes through strict scheme verification.
    if what == "pub-number" {
        let submitted_scheme = chosen.scheme.or_else(|| {
            (!chosen.segments.is_empty()).then_some(ComposedScheme {
                segments: chosen.segments,
                pattern: String::new(),
            })
        });
        if let Some(scheme) = submitted_scheme {
            state.pending_scheme = Some(scheme);
            state.custom_mpn = chosen_norm;
            state.custom_mpn_actor = by.into();
            return ask(state, "pub-verify-scheme", Phase::PartNumber);
        }
        if chosen.from_image && !chosen_norm.is_empty() && has_digit(&chosen_norm) {
            state.pending_scheme = Some(ComposedScheme {
                segments: vec![SchemeSegment {
                    text: chosen_norm.clone(),
                    quote: chosen.quote,
                    meaning: String::new(),
                    page: chosen.page,
                    from_image: true,
                }],
                pattern: "page_image".into(),
            });
            state.custom_mpn = chosen_norm;
            state.custom_mpn_actor = by.into();
            return ask(state, "pub-verify-scheme", Phase::PartNumber);
        }
    }
    // Explicit stop (or empty choice) on an unprinted-number decision (no candidates)
    // ends unpublished cleanly without manufacturing a fake candidate.
    if what == "pub-number"
        && asked.candidates.is_empty()
        && (chosen_norm.is_empty() || chosen_norm.eq_ignore_ascii_case("stop"))
    {
        let mut settled = asked;
        settled.answer = Some(answer(
            "stop",
            by,
            format!(
                "{} chose to stop without publishing an unprinted part number.",
                crate::actor_phrase(by)
            ),
            Vec::new(),
            Confidence::High,
        ));
        settled.status = Status::Settled;
        state.asking = None;
        let mut requests = vec![Request::Record {
            decisions: vec![settled],
        }];
        requests.extend(unpublished(
            state,
            &format!(
                "{} stopped at part number confirmation",
                crate::actor_phrase(by)
            ),
        ));
        return requests;
    }
    // Not one of the listed candidates: for `pub-number`, allow submitting an
    // exact printed order code and verify it strictly against the ordering page.
    let Some(taken) = asked
        .candidates
        .iter()
        .find(|c| c.value == chosen.value || normalize_hyphens(&c.value) == chosen_norm)
    else {
        if what == "pub-number" && !chosen_norm.is_empty() && has_digit(&chosen_norm) {
            state.custom_mpn = chosen_norm;
            state.custom_mpn_actor = by.into();
            return ask(state, "pub-verify-mpn", Phase::PartNumber);
        }
        state.early_ordering_invalid = state.early_ordering_invalid.saturating_add(1);
        if state.early_ordering_invalid >= 2 {
            state.asking = None;
            return unpublished(state, "no valid choice was submitted");
        }
        let phase = match what {
            "pub-number" => Phase::PartNumber,
            "pub-maker" => Phase::Manufacturer,
            _ => Phase::Publish,
        };
        return ask(state, what, phase);
    };
    // An ordering-scheme placeholder candidate MUST NOT settle without verified
    // `scheme.segments` provenance.
    if what == "pub-number"
        && taken
            .evidence
            .iter()
            .all(|e| e.location == ORDERING_SCHEME_LOCATION)
    {
        state.early_ordering_invalid = state.early_ordering_invalid.saturating_add(1);
        if state.early_ordering_invalid >= 2 {
            state.asking = None;
            return unpublished(
                state,
                "composed order code requires verified scheme.segments",
            );
        }
        state.note = "Composed order codes require `scheme.segments` citing each printed segment quote on the ordering page.".into();
        return ask(state, "pub-number", Phase::PartNumber);
    }
    state.early_ordering_invalid = 0;
    // The folder: recorded once the write answers, with what it wrote; or
    // now, kept in this project.
    if what == "pub-folder" {
        state.asking = None;
        state.folder_choice = taken.value.clone();
        state.folder_actor = by.into();
        let picked = taken
            .value
            .strip_prefix(FOLDER)
            .and_then(|k| k.strip_prefix(':'))
            .and_then(|k| k.parse::<usize>().ok())
            .and_then(|k| state.folders.get(k).cloned());
        if let Some(folder) = picked {
            state.folder = folder;
            return ask(state, "pub-preview", Phase::Publish);
        }
        if taken.value == CREATE {
            state.creating = true;
            state.folder = [String::new(), PERSONAL.into()];
            return ask(state, "pub-create", Phase::Publish);
        }
        let mut kept = asked.clone();
        kept.answer = Some(answer(
            HERE,
            by,
            format!("Chosen by {}.", crate::actor_phrase(by)),
            Vec::new(),
            Confidence::High,
        ));
        kept.status = Status::Settled;
        let mut requests = vec![Request::Record {
            decisions: vec![kept],
        }];
        requests.extend(finished(
            state,
            "you kept it out of your library folder, so a run in another project makes it again",
        ));
        return requests;
    }
    let visual_only = !taken.evidence.is_empty()
        && taken
            .evidence
            .iter()
            .all(|e| e.location.contains("visual review"));
    let printed = !visual_only
        && taken
            .evidence
            .iter()
            .any(|e| e.source == Source::Document && e.page > 0);
    let resolved_value = if what == "pub-number" {
        normalize_hyphens(&taken.value)
    } else {
        taken.value.clone()
    };
    let mut settled = if visual_only && what != "pub-ask" {
        decision(
            &asked.id,
            &asked.kind,
            asked.question.clone(),
            answer(
                &resolved_value,
                "page_image",
                format!(
                    "Chosen by {} from page image; unverified visual reading requires confirmation.",
                    crate::actor_phrase(by)
                ),
                vec![verified(
                    "page_image",
                    false,
                    "read_from_page_image; unverified visual reading requires confirmation",
                )],
                Confidence::Low,
            ),
            Status::Unverified,
        )
    } else {
        decision(
            &asked.id,
            &asked.kind,
            asked.question.clone(),
            answer(
                &resolved_value,
                by,
                format!("Chosen by {}.", crate::actor_phrase(by)),
                if what == "pub-ask" {
                    Vec::new()
                } else {
                    vec![verified("printed-on-page", printed, "")]
                },
                if printed || what == "pub-ask" {
                    Confidence::High
                } else {
                    Confidence::Low
                },
            ),
            Status::Settled,
        )
    };
    settled.candidates = asked.candidates.clone();
    state.asking = None;
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(match what {
        "pub-number" => {
            state.mpn = resolved_value;
            if visual_only {
                state.flag(
                    "part.number.page_image",
                    None,
                    format!(
                        "Order code \"{}\" was read from a page image without searchable text verification; confirm visually against the datasheet.",
                        state.mpn
                    ),
                );
            }
            state.mpn_source = taken
                .evidence
                .iter()
                .find(|e| e.location == NON_IDENTITY_COLUMN_LOCATION)
                .map(|e| e.quote.clone())
                .unwrap_or_default();
            if let Some(mismatch) = taken
                .evidence
                .iter()
                .find(|e| e.location == PACKAGE_MISMATCH_LOCATION)
            {
                state.flag(
                    "part.package_mismatch",
                    None,
                    format!(
                        "Selected orderable part {} conflicts with the drafted package ({}); verify footprint compatibility before publishing.",
                        state.mpn, mismatch.quote
                    ),
                );
            }
            ask(state, "pub-reread", Phase::Manufacturer)
        }
        "pub-maker" => {
            state.manufacturer = taken.value.clone();
            state.mpn = strip_manufacturer_prefix(&state.mpn, &state.manufacturer);
            crate::ratings::start(state)
        }
        _ if taken.value == PUBLISH => {
            let label = crate::pins::cut(format!("Publish {}", state.mpn));
            let mut publish = vec![Request::Checkpoint { label }];
            publish.extend(ask(state, "pub-publish", Phase::Publish));
            publish
        }
        _ => unpublished(
            state,
            &format!("{} kept it as drafts", crate::actor_phrase(by)),
        ),
    });
    requests
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(number: u32, text: &str) -> String {
        format!("=== page {number} ===\n{text}\n")
    }

    #[test]
    fn a_part_number_with_a_space_is_the_run_the_ordering_table_prints() {
        let text = format!(
            "{}{}",
            page(1, "Northwind Micro NWX 7731A precision switch"),
            page(4, "ORDERING INFORMATION NWX 7731A QFN-16 TAPE AND REEL")
        );
        let pages = pages_of(&text);
        let name = ["Northwind", "Micro", "NWX", "7731A"];
        assert_eq!(
            printed_runs(&name, &pages, &[4]),
            [("NWX 7731A".to_string(), 4)]
        );
        assert_eq!(
            printed_runs(&name, &pages, &[]),
            [("Northwind Micro NWX 7731A".to_string(), 1)]
        );
        assert_eq!(
            rest_of("Northwind Micro NWX 7731A", "NWX 7731A"),
            ["Northwind", "Micro"]
        );
    }

    #[test]
    fn a_word_inside_a_longer_one_is_not_printed() {
        let pages = pages_of(&page(3, "EXR-6DBVR SOT-23-6"));
        assert!(printed_runs(&["EXR-6"], &pages, &[]).is_empty());
        assert_eq!(
            printed_runs(&["exr-6dbvr."], &pages, &[]),
            [("exr-6dbvr.".to_string(), 3)]
        );
    }

    #[test]
    fn single_verified_only_matches_unambiguous_document_evidence() {
        let doc = Candidate {
            value: "Northwind Micro".into(),
            title: "Northwind Micro, as page 1 prints it".into(),
            evidence: vec![Evidence {
                source: Source::Document,
                reference: "exr6.pdf".into(),
                page: 1,
                location: "page text".into(),
                quote: "Northwind Micro".into(),
            }],
        };
        let person = Candidate {
            value: "Exemplar".into(),
            title: "Exemplar, as you typed it".into(),
            evidence: vec![Evidence {
                source: Source::Person,
                reference: "part".into(),
                page: 0,
                location: "the part's name".into(),
                quote: "Exemplar EXR-6DBVR".into(),
            }],
        };
        let make = |candidates| Decision {
            id: "part/manufacturer".into(),
            kind: KIND_MAKER.into(),
            question: "Who makes EXR-6DBVR?".into(),
            candidates,
            answer: None,
            status: Status::Person,
        };
        assert_eq!(
            single_verified(&make(vec![doc.clone()])).map(|(c, p)| (c.value.as_str(), p)),
            Some(("Northwind Micro", 1))
        );
        assert!(single_verified(&make(vec![person.clone()])).is_none());
        assert!(single_verified(&make(vec![doc, person])).is_none());
        assert!(single_verified(&make(Vec::new())).is_none());
    }

    #[test]
    fn space_grouped_numeric_order_code_matches_and_never_swaps_maker_for_mpn() -> Result<(), String>
    {
        let mut state = crate::tests::started("Bosch Sensortec 0273141185")?;
        state.pages.document = "bme280.pdf".into();
        state.pages.ordering = 0;

        let p1 = page(
            1,
            "BME280 – Data sheet\nSales Part Number (SPN) 0 273 141 185\nBosch Sensortec GmbH",
        );
        // 1. Space-grouped "0 273 141 185" matches "0273141185" preserving leading zero,
        //    excluding digitless "Bosch Sensortec" from part/number.
        let decision = number_decision(&state, &p1, 1);
        assert_eq!(decision.candidates.len(), 1, "{:?}", decision.candidates);
        assert_eq!(decision.candidates[0].value, "0273141185");
        assert_eq!(decision.candidates[0].evidence[0].quote, "0 273 141 185");

        let reqs = settle_number(&mut state, decision);
        assert_eq!(state.mpn, "0273141185");
        assert!(reqs.iter().any(|r| matches!(r, Request::Record { .. })));

        // 2. Manufacturer decision then resolves "Bosch Sensortec" from page 1.
        let maker = maker_decision(&state, &p1);
        assert_eq!(maker.candidates.len(), 1, "{:?}", maker.candidates);
        assert_eq!(maker.candidates[0].value, "Bosch Sensortec");

        // 3. Negative control: page printing ONLY "Bosch Sensortec" (no order code)
        //    produces zero MPN candidates (never auto-settles manufacturer as MPN).
        let maker_only = page(1, "Bosch Sensortec\nHumidity and Pressure Sensor");
        let empty = number_decision(&state, &maker_only, 1);
        assert!(
            empty.candidates.is_empty(),
            "digitless manufacturer must not be offered as MPN: {:?}",
            empty.candidates
        );

        // 4. Negative control: even if state.mpn were wrong, a pure-digit code is
        //    never recommended as manufacturer.
        state.mpn = "Bosch Sensortec".into();
        let no_digit_maker = maker_decision(&state, &maker_only);
        assert!(
            no_digit_maker.candidates.is_empty(),
            "pure-digit order code must never be recommended as manufacturer: {:?}",
            no_digit_maker.candidates
        );

        // 5. Exact token-boundary guard: leading/trailing extra digits must NOT match.
        let bad_pages = pages_of(&page(1, "SPN 0 273 141 1850 and 90 273 141 185"));
        assert!(printed_runs(&["0273141185"], &bad_pages, &[]).is_empty());
        assert!(
            printed_runs(&["273"], &pages_of(&page(1, "0273141185")), &[]).is_empty(),
            "partial numeric token must not match inside longer code"
        );
        // Leading zero is preserved: "273141185" must NOT match "0 273 141 185" as full 10-digit code,
        // while "0 273 141 185" matches unspaced "0273141185" bidirectionally.
        let unspaced = pages_of(&page(1, "SPN 0273141185"));
        assert_eq!(
            printed_runs(&["0", "273", "141", "185"], &unspaced, &[]),
            [("0 273 141 185".to_string(), 1)]
        );

        // 6. RC10 negative controls: partial suffix, prefix, interior, and single-token
        //    slices of grouped "0 273 141 185" MUST ALL BE REJECTED (both compact and exact!).
        let grouped = pages_of(&page(
            44,
            "BME280 (part number 0 273 141 185)\nSales Part Number (SPN) 0 273 141 185",
        ));
        for partial in [
            vec!["273141185"],         // missing leading zero (suffix)
            vec!["273", "141", "185"], // spaced suffix
            vec!["0273141"],           // missing tail (prefix)
            vec!["0", "273", "141"],   // spaced prefix
            vec!["273141"],            // interior compact
            vec!["273", "141"],        // interior spaced
            vec!["273"],               // single-token exact interior
            vec!["0"],                 // single-token exact leading
            vec!["185"],               // single-token exact trailing
            vec!["00273141185"],       // extra leading zero
            vec!["0273141186"],        // wrong last digit
        ] {
            assert!(
                printed_runs(&partial, &grouped, &[]).is_empty(),
                "partial/wrong numeric code {partial:?} must NEVER match 0 273 141 185"
            );
        }

        // 7. Line and multi-space/tab cell boundaries: never combine adjacent lines or columns,
        //    while allowing exact whole-cell match beside separate numeric columns.
        let across_lines = pages_of(&page(1, "Part 0 273\n141 185"));
        assert!(printed_runs(&["0273141185"], &across_lines, &[]).is_empty());
        let across_cols = pages_of(&page(1, "100   0 273 141 185   1000"));
        assert_eq!(
            printed_runs(&["0273141185"], &across_cols, &[]),
            [("0273141185".to_string(), 1)]
        );
        assert!(
            printed_runs(&["1000273141185"], &across_cols, &[]).is_empty(),
            "must never concatenate adjacent table columns across multi-space gap"
        );
        assert!(
            printed_runs(&["02731411851000"], &across_cols, &[]).is_empty(),
            "must never concatenate adjacent table columns across multi-space gap"
        );

        // 8. RC11 identity-context & non-MPN anti-label negative controls:
        //    pin labels (5 6 7 8 / 4 3 2 1), page number (44), table number (36),
        //    and alphanumeric document ID (Document number: BST-BME280-DS001-23)
        //    must NEVER auto-settle and MUST emit recommended == "".
        let p44 = page(
            44,
            "Bosch Sensortec | BME280 Data sheet 44 | 60\n\
             Modifications reserved  Document number: BST-BME280-DS001-23 Revision_1.23_012022\n\
             7.7 Marking\n\
             Table 36: Marking of mass production parts\n\
             5 6 7 8\n\
             4 3 2 1\n\
             BME280 (part number 0 273 141 185)",
        );
        // Real part number on p.44 (`part number 0 273 141 185`), both compact
        // and space-grouped, STILL auto-settles!
        for good_part in [
            "Bosch Sensortec 0273141185",
            "Bosch Sensortec 0 273 141 185",
        ] {
            let mut good_p44 = crate::tests::started(good_part)?;
            good_p44.pages.document = "bme280.pdf".into();
            good_p44.pages.ordering = 44;
            let good_dec = number_decision(&good_p44, &p44, 44);
            assert!(
                single_verified(&good_dec).is_some(),
                "labelled `(part number 0 273 141 185)` for {good_part} on p.44 must remain verified: {:?}",
                good_dec.candidates
            );
            let _ = settle_number(&mut good_p44, good_dec);
            assert!(!good_p44.mpn.is_empty());
        }
        // Alphanumeric MPNs after `Table 1:` or `Data sheet:` must NOT be falsely
        // flagged as non-MPN metadata.
        let p_title = page(
            1,
            "Product Data sheet: LM358DR\n\
             Table 1: SN74HC595DR Ordering Information",
        );
        for (part, expected) in [("TI LM358DR", "LM358DR"), ("TI SN74HC595DR", "SN74HC595DR")] {
            let mut ok = crate::tests::started(part)?;
            ok.pages.document = "ti.pdf".into();
            ok.pages.ordering = 1;
            let dec = number_decision(&ok, &p_title, 1);
            assert!(
                single_verified(&dec).is_some(),
                "real alphanumeric MPN {part} after title/table number must verify: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut ok, dec);
            assert_eq!(ok.mpn, expected);
        }

        for bogus in [
            "Bosch Sensortec 5678",
            "Bosch Sensortec 4321",
            "Bosch Sensortec 44",
            "Bosch Sensortec 36",
            "Bosch Sensortec BST-BME280-DS001-23",
        ] {
            let mut st = crate::tests::started(bogus)?;
            st.pages.document = "bme280.pdf".into();
            st.pages.ordering = 44;
            let dec = number_decision(&st, &p44, 44);
            assert!(
                single_verified(&dec).is_none(),
                "{bogus} must NEVER auto-verify on p.44: {:?}",
                dec.candidates
            );
            let reqs = settle_number(&mut st, dec);
            assert!(
                st.mpn.is_empty(),
                "{bogus} must NEVER auto-settle state.mpn, got {:?}",
                st.mpn
            );
            let Some(Request::Decide { recommended, .. }) = reqs.first() else {
                return Err(format!(
                    "expected review-only Decide for {bogus}, got {reqs:?}"
                ));
            };
            assert!(
                recommended.is_empty(),
                "{bogus} must have NO automatic recommendation (even for --accept-recommended), got {recommended:?}"
            );
        }

        // 9. RC11 fallback negative control (BMP280 oversampling bits `010` on p.13):
        //    page_rank must return None for unlabelled numeric bitfield `010`.
        let p13_bmp = page(
            13,
            "Table 5: osrs_t[2:0] settings\n\
             Oversampling setting  osrs_t[2:0]  Measurement\n\
             x2  010  17 bit / 0.0025 C",
        );
        let mut bmp = crate::tests::started("Bosch Sensortec 010")?;
        bmp.pages.document = "bmp280.pdf".into();
        bmp.pages.ordering = 34;
        let bmp_dec = number_decision(&bmp, &p13_bmp, 13);
        assert!(
            page_rank(&p13_bmp, 13, &bmp_dec, "").is_none(),
            "unlabelled oversampling bits 010 on p.13 must NEVER score in fallback page_rank"
        );
        // And an unanchored alphanumeric fallback hit (number_search == 2, best rank == 1)
        // must be review-only (recommended == "") and NEVER labeled "ordering table".
        let p13_alpha = page(13, "See register EXR-99X 0x10 for timing");
        let mut fb = crate::tests::started("Vendor EXR-99X")?;
        fb.pages.document = "doc.pdf".into();
        fb.pages.ordering = 34;
        fb.number_search = 2;
        fb.number_best = [13, 1];
        let fb_dec = number_decision(&fb, &p13_alpha, 13);
        assert_eq!(fb_dec.candidates.len(), 1);
        assert_eq!(
            fb_dec.candidates[0].evidence[0].location,
            FALLBACK_REVIEW_LOCATION
        );
        assert!(single_verified(&fb_dec).is_none());
        let fb_reqs = settle_number(&mut fb, fb_dec);
        let Some(Request::Decide { recommended, .. }) = fb_reqs.first() else {
            return Err(format!(
                "expected review-only Decide for unanchored fallback, got {fb_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());
        Ok(())
    }

    #[test]
    fn ordering_table_columns_reject_markings_packages_and_resolve_orderables() -> Result<(), String>
    {
        // 1. Winbond p.76: PRODUCT NUMBER vs TOP SIDE MARKING (including prose above table
        //    and wrapped package rows).
        let p76_wb = page(
            76,
            "11.1 Valid Part Numbers and Top Side Marking\n\
             The following table provides the valid part numbers for the W25Q128JV SpiFlash Memory.\n\
             Winbond SpiFlash memories use a 12-digit Product Number for ordering. However, due to limited space, the Top Side Marking on all packages uses an abbreviated 10-digit number.\n\
             W25Q128JV-IQ DENSITY PRODUCT NUMBER TOP SIDE MARKING\n\
             S\n\
             SOIC-8 208-mil 128M-bit W25Q128JVSIQ 25Q128JVSQ\n\
             F\n\
             SOIC-16 300-mil 128M-bit W25Q128JVFIQ 25Q128JVFQ\n\
             B(1)\n\
             TFBGA-24 8x6-mm\n\
             (5x5 Ball Array)\n\
             128M-bit W25Q128JVBIQ 25Q128JVBQ\n\
             W25Q128JV-JQ DENSITY PRODUCT NUMBER TOP SIDE MARKING\n\
             S\n\
             SOIC-8 208-mil 128M-bit W25Q128JVSJQ  Q128JVSJQ\n\
             Continued – next page",
        );
        // Positive: real product numbers (full row and wrapped row) auto-settle.
        for (part, expected) in [
            ("Winbond W25Q128JVSIQ", "W25Q128JVSIQ"),
            ("Winbond W25Q128JVBIQ", "W25Q128JVBIQ"),
            ("Winbond W25Q128JVSJQ", "W25Q128JVSJQ"),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "w25q.pdf".into();
            st.pages.ordering = 76;
            let dec = number_decision(&st, &p76_wb, 76);
            assert!(
                single_verified(&dec).is_some(),
                "real Winbond product number {part} must auto-verify: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st, dec);
            assert_eq!(st.mpn, expected);
        }
        // Negative + resolution: top-side marking `25Q128JVSQ` must NEVER auto-settle;
        // must pause with recommended == "" and offer `W25Q128JVSIQ` citing both fields.
        let mut wb_mark = crate::tests::started("Winbond 25Q128JVSQ")?;
        wb_mark.pages.document = "w25q.pdf".into();
        wb_mark.pages.ordering = 76;
        let wb_mark_dec = number_decision(&wb_mark, &p76_wb, 76);
        assert!(
            single_verified(&wb_mark_dec).is_none(),
            "{:?}",
            wb_mark_dec.candidates
        );
        assert_eq!(wb_mark_dec.candidates.len(), 1);
        assert_eq!(wb_mark_dec.candidates[0].value, "W25Q128JVSIQ");
        assert!(
            wb_mark_dec.candidates[0]
                .evidence
                .iter()
                .any(|e| e.quote.contains("W25Q128JVSIQ") && e.quote.contains("25Q128JVSQ")),
            "{:?}",
            wb_mark_dec.candidates[0].evidence
        );
        let wb_reqs = settle_number(&mut wb_mark, wb_mark_dec);
        assert!(wb_mark.mpn.is_empty());
        let Some(Request::Decide { recommended, .. }) = wb_reqs.first() else {
            return Err(format!(
                "expected Decide for Winbond marking, got {wb_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());

        // 2. ST p.18: Order code vs Marking vs Package vs Base qty, including
        //    `SC6 = SOT23-6L` scheme legend above Table 6.
        let p18_st = page(
            18,
            "4 Ordering information\n\
             Packages\n\
             SC6 = SOT23-6L\n\
             P6 = SOT-666\n\
             Table 6. Ordering information\n\
             Order code Marking Package Weight Base qty. Delivery mode\n\
             USBLC6-2SC6 (1) UL26 SOT23-6L 16.7 mg 3000 Tape and reel\n\
             USBLC6-2P6 (1) F SOT-666 2.9 mg 3000 Tape and reel\n\
             1. The marking code can be rotated by 90° to differentiate assembly location.",
        );
        // Positive: real ST order codes auto-settle.
        for (part, expected) in [
            ("STMicroelectronics USBLC6-2SC6", "USBLC6-2SC6"),
            ("STMicroelectronics USBLC6-2P6", "USBLC6-2P6"),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "st.pdf".into();
            st.pages.ordering = 18;
            let dec = number_decision(&st, &p18_st, 18);
            assert!(
                single_verified(&dec).is_some(),
                "real ST order code {part} must auto-verify: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st, dec);
            assert_eq!(st.mpn, expected);
        }
        // Negative + resolution: ST marking `UL26` resolves to `USBLC6-2SC6` review-only.
        let mut st_mark = crate::tests::started("STMicroelectronics UL26")?;
        st_mark.pages.document = "st.pdf".into();
        st_mark.pages.ordering = 18;
        let st_mark_dec = number_decision(&st_mark, &p18_st, 18);
        assert!(single_verified(&st_mark_dec).is_none());
        assert_eq!(st_mark_dec.candidates.len(), 1);
        assert_eq!(st_mark_dec.candidates[0].value, "USBLC6-2SC6");
        let st_mark_reqs = settle_number(&mut st_mark, st_mark_dec);
        assert!(st_mark.mpn.is_empty());
        let Some(Request::Decide { recommended, .. }) = st_mark_reqs.first() else {
            return Err(format!(
                "expected Decide for ST marking, got {st_mark_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());
        // Negative: ST package `SOT23-6L` (even with `SC6 = SOT23-6L` above Table 6!)
        // and base qty `3000` must NEVER auto-verify and must have recommended == "".
        for bogus in ["STMicroelectronics SOT23-6L", "STMicroelectronics 3000"] {
            let mut st = crate::tests::started(bogus)?;
            st.pages.document = "st.pdf".into();
            st.pages.ordering = 18;
            let dec = number_decision(&st, &p18_st, 18);
            assert!(
                single_verified(&dec).is_none(),
                "{bogus} must NEVER auto-verify on ST p.18: {:?}",
                dec.candidates
            );
            let reqs = settle_number(&mut st, dec);
            assert!(st.mpn.is_empty());
            let Some(Request::Decide { recommended, .. }) = reqs.first() else {
                return Err(format!(
                    "expected review-only Decide for {bogus}, got {reqs:?}"
                ));
            };
            assert!(recommended.is_empty());
        }

        // 3. Diodes p.12: rowspanned Package/Temp + Condition | Part Number | Marking ID | Packing.
        let p12_ap = page(
            12,
            "Package Temperature\n\
             Range Condition Part Number Marking ID Packing\n\
             SOT25 -40 to +85°C\n\
             3.3V AP2112K-3.3TRG1 G3P 3000/7‖/Tape & Reel",
        );
        let mut ap_ok = crate::tests::started("Diodes Incorporated AP2112K-3.3TRG1")?;
        ap_ok.pages.document = "ap2112.pdf".into();
        ap_ok.pages.ordering = 12;
        let ap_dec = number_decision(&ap_ok, &p12_ap, 12);
        assert!(
            single_verified(&ap_dec).is_some(),
            "{:?}",
            ap_dec.candidates
        );
        let mut ap_mark = crate::tests::started("Diodes Incorporated G3P")?;
        ap_mark.pages.document = "ap2112.pdf".into();
        ap_mark.pages.ordering = 12;
        let ap_mark_dec = number_decision(&ap_mark, &p12_ap, 12);
        assert!(single_verified(&ap_mark_dec).is_none());
        assert_eq!(ap_mark_dec.candidates[0].value, "AP2112K-3.3TRG1");

        // 4. Real TI wrapped multi-line header (verbatim extraction including
        //    `Lead finish/`, `Ball material`, `(4)`, `MSL rating/`, `Peak reflow`,
        //    `(5)`, blank lines, and `N/A for Pkg Type` military rows before
        //    commercial rows):
        //    - ambiguous marking `HC595` stops with recommended == "" and resolves
        //      to orderable part numbers;
        //    - MSL rating `Level-1-260C-UNLIM` stops review-only with recommended == "";
        //    - real orderables `SN74HC595DR` and `NE555P` auto-verify cleanly.
        let p17_ti = page(
            17,
            "PACKAGE OPTION ADDENDUM\n\
             www.ti.com 18-Sep-2026\n\
             \n\
             PACKAGING INFORMATION\n\
             Orderable part number Status\n\
             (1)\n\
             Material type\n\
             (2)\n\
             Package | Pins Package qty | Carrier RoHS\n\
             (3)\n\
             Lead finish/\n\
             Ball material\n\
             (4)\n\
             \n\
             MSL rating/\n\
             Peak reflow\n\
             (5)\n\
             \n\
             Op temp (°C) Part marking\n\
             (6)\n\
             \n\
             5962-86816012A NRND Production LCCC (FK) | 20 55 | TUBE No SNPB N/A for Pkg Type -55 to 125 5962-\n\
             86816012A\n\
             SNJ54HC\n\
             595FK\n\
             SN54HC595J NRND Production CDIP (J) | 16 25 | TUBE No SNPB N/A for Pkg Type -55 to 125 SN54HC595J\n\
             SN74HC595DBR Active Production SSOP (DB) | 16 2000 | LARGE T&R Yes NIPDAU Level-1-260C-UNLIM -40 to 85 HC595\n\
             SN74HC595DR Active Production SOIC (D) | 16 2500 | LARGE T&R Yes NIPDAU | SN Level-1-260C-UNLIM -40 to 85 HC595\n\
             NE555P Active Production PDIP (P) | 8 50 | TUBE Yes NIPDAU N/A for Pkg Type 0 to 70 NE555P",
        );
        for part in ["Texas Instruments SN74HC595DR", "Texas Instruments NE555P"] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ti.pdf".into();
            st.pages.ordering = 17;
            let dec = number_decision(&st, &p17_ti, 17);
            assert!(
                single_verified(&dec).is_some(),
                "{part}: {:?}",
                dec.candidates
            );
        }
        let mut ti_mark = crate::tests::started("Texas Instruments HC595")?;
        ti_mark.pages.document = "ti.pdf".into();
        ti_mark.pages.ordering = 17;
        let ti_mark_dec = number_decision(&ti_mark, &p17_ti, 17);
        assert!(
            single_verified(&ti_mark_dec).is_none(),
            "{:?}",
            ti_mark_dec.candidates
        );
        let values: Vec<&str> = ti_mark_dec
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(values, ["SN74HC595DBR", "SN74HC595DR"]);
        let ti_reqs = settle_number(&mut ti_mark, ti_mark_dec);
        assert!(ti_mark.mpn.is_empty());
        let Some(Request::Decide { recommended, .. }) = ti_reqs.first() else {
            return Err(format!(
                "expected Decide for TI ambiguous marking, got {ti_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());

        // With drafted package `SOIC-16`, conflicting `SSOP (DB)` rows are filtered out
        // and only `SOIC` orderables are offered; choosing `SN74HC595DR` then consumes
        // `HC595` via `mpn_source` so `maker_decision` offers `Texas Instruments`,
        // NEVER `HC595` or `Texas Instruments HC595`.
        let mut ti_soic = crate::tests::started("Texas Instruments HC595")?;
        ti_soic.pages.document = "ti.pdf".into();
        ti_soic.pages.ordering = 17;
        ti_soic.code = "SOIC-16".into();
        ti_soic.terminals = 16;
        let ti_soic_dec = number_decision(&ti_soic, &p17_ti, 17);
        let soic_vals: Vec<&str> = ti_soic_dec
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            soic_vals,
            ["SN74HC595DR"],
            "drafted SOIC-16 must filter out SSOP SN74HC595DBR: {:?}",
            ti_soic_dec.candidates
        );
        // Same-family pin-count mismatch (SOIC-8 vs SOIC-16) filters by drafted terminals too.
        let p_pins = page(
            1,
            "Order code Package Marking\n\
             DEV-8S SOIC-8 MK1\n\
             DEV-16S SOIC-16 MK1",
        );
        let mut pin_chk = crate::tests::started("Vendor MK1")?;
        pin_chk.pages.document = "p.pdf".into();
        pin_chk.pages.ordering = 1;
        pin_chk.code = "SOIC-16".into();
        pin_chk.terminals = 16;
        let pin_dec = number_decision(&pin_chk, &p_pins, 1);
        let pin_vals: Vec<&str> = pin_dec
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(pin_vals, ["DEV-16S"], "{:?}", pin_dec.candidates);
        let _ = settle_number(&mut ti_soic, ti_soic_dec);
        let _ = answered(&mut ti_soic, "pub-number", r#"{"value":"SN74HC595DR"}"#);
        assert_eq!(ti_soic.mpn, "SN74HC595DR");
        assert_eq!(ti_soic.mpn_source, "HC595");
        let ti_maker_dec = maker_decision(&ti_soic, &p17_ti);
        let maker_vals: Vec<&str> = ti_maker_dec
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            maker_vals,
            ["Texas Instruments"],
            "maker after marking choice must strip HC595 and offer Texas Instruments: {:?}",
            ti_maker_dec.candidates
        );

        // Active rows rank ahead of Obsolete rows (e.g. LM358DR before Obsolete LM358D).
        let p39_lm = page(
            39,
            "Orderable part number Status\n\
             (1)\n\
             Material type\n\
             (2)\n\
             Package | Pins Package qty | Carrier RoHS\n\
             (3)\n\
             Lead finish/\n\
             Ball material\n\
             (4)\n\
             MSL rating/\n\
             Peak reflow\n\
             (5)\n\
             Op temp (°C) Part marking\n\
             (6)\n\
             LM358D Obsolete Production SOIC (D) | 8 - - Call TI Call TI 0 to 70 LM358\n\
             LM358DR Active Production SOIC (D) | 8 2500 | LARGE T&R Yes NIPDAU Level-1-260C-UNLIM 0 to 70 LM358",
        );
        let mut lm = crate::tests::started("Texas Instruments LM358")?;
        lm.pages.document = "lm358.pdf".into();
        lm.pages.ordering = 39;
        lm.code = "SOIC-8".into();
        let lm_dec = number_decision(&lm, &p39_lm, 39);
        assert!(single_verified(&lm_dec).is_none());
        let lm_vals: Vec<&str> = lm_dec.candidates.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(lm_vals, ["LM358DR", "LM358D"]);
        let _ = settle_number(&mut lm, lm_dec);
        let _ = answered(&mut lm, "pub-number", r#"{"value":"LM358DR"}"#);
        assert_eq!(lm.mpn_source, "LM358");
        let lm_maker = maker_decision(&lm, &p39_lm);
        let lm_maker_vals: Vec<&str> = lm_maker
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(lm_maker_vals, ["Texas Instruments"]);

        let mut ti_msl = crate::tests::started("Texas Instruments Level-1-260C-UNLIM")?;
        ti_msl.pages.document = "ti.pdf".into();
        ti_msl.pages.ordering = 17;
        let ti_msl_dec = number_decision(&ti_msl, &p17_ti, 17);
        assert!(
            single_verified(&ti_msl_dec).is_none(),
            "{:?}",
            ti_msl_dec.candidates
        );
        let ti_msl_reqs = settle_number(&mut ti_msl, ti_msl_dec);
        assert!(ti_msl.mpn.is_empty());
        let Some(Request::Decide { recommended, .. }) = ti_msl_reqs.first() else {
            return Err(format!(
                "expected Decide for TI MSL rating, got {ti_msl_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());

        // 5. Espressif p.3 with footnote digits on headers: `ESP32-S3-WROOM-1-N16R8` verifies;
        //    Flash size `16` stops review-only.
        let p3_esp = page(
            3,
            "Part Number2 Flash3, 4 PSRAM4 Ambient Temp.5 (°C) Size6 (mm)\n\
             ESP32-S3-WROOM-1-N16R8 16 MB (Quad SPI) 8 MB (Octal SPI) –40 ~ 65",
        );
        let mut esp_ok = crate::tests::started("Espressif ESP32-S3-WROOM-1-N16R8")?;
        esp_ok.pages.document = "esp.pdf".into();
        esp_ok.pages.ordering = 3;
        assert!(single_verified(&number_decision(&esp_ok, &p3_esp, 3)).is_some());
        let mut esp_bad = crate::tests::started("Espressif 16")?;
        esp_bad.pages.document = "esp.pdf".into();
        esp_bad.pages.ordering = 3;
        assert!(single_verified(&number_decision(&esp_bad, &p3_esp, 3)).is_none());

        // 6. AMS1117 multi-column package MPN table (no Marking / single Identity header)
        //    must still verify interior package column `AMS1117-3.3`.
        let p1_ams = page(
            1,
            "ORDERING INFORMATION:\n\
             PACKAGE TYPE OPERATING JUNCTION\n\
             TO-252 SOT-223 8L SOIC TEMPERATURE RANGE\n\
             AMS1117CD-3.3  AMS1117-3.3  AMS1117CS-3.3 -40 to 125° C",
        );
        let mut ams_ok = crate::tests::started("AMS AMS1117-3.3")?;
        ams_ok.pages.document = "ams.pdf".into();
        ams_ok.pages.ordering = 1;
        assert!(single_verified(&number_decision(&ams_ok, &p1_ams, 1)).is_some());

        // 7. RC15 direct-MPN package/pin-count mismatch controls:
        //    - SN74HC595DBR (SSOP-16) on drafted SOIC-16 -> stops with recommended == ""
        //      and structured PACKAGE_MISMATCH_LOCATION; explicit choice flags part.package_mismatch.
        //    - W25Q128JVFIQ (SOIC-16) on drafted SOIC-8 -> stops with recommended == ""
        //      and flags part.package_mismatch on choice.
        //    - W25Q128JVPIQ (WSON-8) on drafted SOIC-8 -> stops with recommended == ""
        //      and flags part.package_mismatch on choice.
        //    - Matching direct MPNs (SN74HC595DR on SOIC-16, W25Q128JVSIQ on SOIC-8)
        //      still auto-settle cleanly with zero warnings.
        let p76_wson = page(
            76,
            "W25Q128JV-IQ DENSITY PRODUCT NUMBER TOP SIDE MARKING\n\
             S\n\
             SOIC-8 208-mil 128M-bit W25Q128JVSIQ 25Q128JVSQ\n\
             F\n\
             SOIC-16 300-mil 128M-bit W25Q128JVFIQ 25Q128JVFQ\n\
             P\n\
             WSON-8 6x5-mm 128M-bit W25Q128JVPIQ 25Q128JVPQ\n\
             B(1)\n\
             TFBGA-24 8x6-mm\n\
             (5x5 Ball Array)\n\
             128M-bit W25Q128JVBIQ 25Q128JVBQ",
        );
        let p12_ap_full = page(
            12,
            "Package Temperature\n\
             Range Condition Part Number Marking ID Packing\n\
             SOT25 -40 to +85°C\n\
             1.2V AP2112K-1.2TRG1 G3L 3000/7‖/Tape & Reel\n\
             3.3V AP2112K-3.3TRG1 G3P 3000/7‖/Tape & Reel\n\
             SO-8 -40 to +85°C\n\
             1.2V AP2112M-1.2TRG1 2112M-1.2G1 4000/13‖/Tape & Reel\n\
             2.5V AP2112M-2.5TRG1 2112M-2.5G1 4000/13‖/Tape & Reel\n\
             3.3V AP2112M-3.3TRG1 2112M-3.3G1 4000/13‖/Tape & Reel",
        );
        for (part, mpn, text, ord_page, draft_code, draft_pins) in [
            (
                "Texas Instruments SN74HC595DBR",
                "SN74HC595DBR",
                &p17_ti,
                17,
                "SOIC-16",
                16,
            ),
            (
                "Winbond W25Q128JVFIQ",
                "W25Q128JVFIQ",
                &p76_wson,
                76,
                "SOIC-8",
                8,
            ),
            (
                "Winbond W25Q128JVPIQ",
                "W25Q128JVPIQ",
                &p76_wson,
                76,
                "SOIC-8",
                8,
            ),
            (
                "Winbond W25Q128JVBIQ",
                "W25Q128JVBIQ",
                &p76_wson,
                76,
                "SOIC-8",
                8,
            ),
            (
                "Diodes Incorporated AP2112M-2.5TRG1",
                "AP2112M-2.5TRG1",
                &p12_ap_full,
                12,
                "SOT25",
                5,
            ),
            (
                "Diodes Incorporated AP2112M-3.3TRG1",
                "AP2112M-3.3TRG1",
                &p12_ap_full,
                12,
                "SOT25",
                5,
            ),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "doc.pdf".into();
            st.pages.ordering = ord_page;
            st.code = draft_code.into();
            st.terminals = draft_pins;
            let dec = number_decision(&st, text, ord_page);
            assert!(
                single_verified(&dec).is_none(),
                "conflicting direct MPN {part} against {draft_code} must NEVER auto-verify: {:?}",
                dec.candidates
            );
            assert!(
                dec.candidates[0]
                    .evidence
                    .iter()
                    .any(|e| e.location == PACKAGE_MISMATCH_LOCATION),
                "conflicting direct MPN {part} must carry structured PACKAGE_MISMATCH_LOCATION: {:?}",
                dec.candidates
            );
            let reqs = settle_number(&mut st, dec);
            assert!(st.mpn.is_empty());
            let Some(Request::Decide { recommended, .. }) = reqs.first() else {
                return Err(format!(
                    "expected review-only Decide for {part}, got {reqs:?}"
                ));
            };
            assert!(
                recommended.is_empty(),
                "conflicting direct MPN {part} must emit recommended == \"\", got {recommended:?}"
            );
            // Mutate rendered title before choice to prove warning relies on structured
            // evidence location, NOT title text.
            if let Some(asking) = st.asking.as_mut() {
                asking.candidates[0].title = "custom title".into();
            }
            let _ = answered(&mut st, "pub-number", &format!(r#"{{"value":"{mpn}"}}"#));
            assert!(
                st.review_notes
                    .iter()
                    .any(|n| n.code == "part.package_mismatch"
                        && n.message.contains("conflicts with drafted")),
                "choosing conflicting direct MPN {part} must record part.package_mismatch: {:?}",
                st.review_notes
            );
        }
        // Matching direct MPNs with matching drafted package still auto-settle cleanly.
        for (part, expected, text, ord_page, draft_code, draft_pins) in [
            (
                "Texas Instruments SN74HC595DR",
                "SN74HC595DR",
                &p17_ti,
                17,
                "SOIC-16",
                16,
            ),
            (
                "Winbond W25Q128JVSIQ",
                "W25Q128JVSIQ",
                &p76_wson,
                76,
                "SOIC-8",
                8,
            ),
            (
                "Diodes Incorporated AP2112K-3.3TRG1",
                "AP2112K-3.3TRG1",
                &p12_ap_full,
                12,
                "SOT25",
                5,
            ),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "doc.pdf".into();
            st.pages.ordering = ord_page;
            st.code = draft_code.into();
            st.terminals = draft_pins;
            let dec = number_decision(&st, text, ord_page);
            assert!(
                single_verified(&dec).is_some(),
                "matching direct MPN {part} on {draft_code} must auto-verify: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st, dec);
            assert_eq!(st.mpn, expected);
            assert!(st.review_notes.is_empty());
        }
        Ok(())
    }

    #[test]
    fn explicit_pins_column_and_jedec_outline_numbers_avoid_false_package_conflicts()
    -> Result<(), String> {
        // 1. JEDEC numeric-outline 2-segment and compact non-pin tokens must return None.
        for outline in [
            "TO-220", "TO-263", "TO-252", "SOT-23", "SOT-223", "SOT-89", "SC-70", "SOD-123",
            "DO-214", "TSOT-23", "TO220", "SOT23", "SOT223", "SC70",
        ] {
            assert_eq!(
                package_token_pins(outline),
                None,
                "outline-only token {outline} must not be parsed as pin count"
            );
        }

        // 2. 3-segment JEDEC, genuine 2-segment pin counts, and compact pin aliases are preserved.
        for (token, expected) in [
            ("SOT-23-5", 5),
            ("SOT-23-6", 6),
            ("SC-70-6", 6),
            ("TO-263-5", 5),
            ("TO-220-3", 3),
            ("SOIC-16", 16),
            ("SO-8", 8),
            ("TSSOP-24", 24),
            ("WSON-8", 8),
            ("TFBGA-24", 24),
            ("DIP-18", 18),
            ("SOT23-5", 5),
            ("SOT23-6L", 6),
            ("SOT89-5", 5),
            ("SC70-5", 5),
            ("SOT25", 5),
            ("SOT26", 6),
            ("SOT353", 5),
            ("SOT363", 6),
        ] {
            assert_eq!(
                package_token_pins(token),
                Some(expected),
                "expected {token} -> {expected} pins"
            );
        }

        // 3. TI Package | Pins rows (TO-220 (NDE) | 3, SOT-23 (DBV) | 5, SOT-223 (DCY) | 4)
        //    and explicit Pins-column / outline-only rows auto-verify cleanly.
        let p23_ti_to220 = page(
            23,
            "Orderable part number Status Material type Package | Pins Package qty | Carrier RoHS Lead finish/ Ball material MSL rating/ Peak reflow Op temp (°C) Part marking\n\
             LM7805CT/NOPB Active Production TO-220 (NDE) | 3 45 | TUBE ROHS Exempt SN Level-1-NA-UNLIM 0 to 125 LM340T5\n\
             LM7805MP/NOPB Active Production SOT-223 (DCY) | 4 1000 | SMALL T&R Yes SN Level-1-260C-UNLIM 0 to 125 N00A\n\
             LM7805S/NOPB Active Production TO-263 (KTT) | 3 45 | TUBE ROHS Exempt SN Level-3-245C-168 HR 0 to 125 LM340S\n\
             LM7805MISMATCH/NOPB Active Production TO-220 (NDE) | 5 45 | TUBE ROHS Exempt SN Level-1-NA-UNLIM 0 to 125 LM340X",
        );
        let p45_ti_sot23 = page(
            45,
            "Orderable part number Status Material type Package | Pins Package qty | Carrier RoHS Lead finish/ Ball material MSL rating/ Peak reflow Op temp (°C) Part marking\n\
             TPS7A2033PDBVR Active Production SOT-23 (DBV) | 5 3000 | LARGE T&R Yes NIPDAU Level-1-260C-UNLIM -40 to 125 2A5F\n\
             TPS7A2033BAD3R Active Production SOT-23 (DBV) | 3 3000 | LARGE T&R Yes NIPDAU Level-1-260C-UNLIM -40 to 125 2A53",
        );
        let p10_explicit_pins = page(
            10,
            "Part Number Package Type Pins Packing\n\
             EX-TO263-3 TO-263 3 Tube\n\
             EX-SC70-6 SC-70 6 Reel\n\
             EX-SOD123-2 SOD-123 2 Reel\n\
             EX-SOT89-5 SOT89-5 5 Reel",
        );
        let p11_outline_only = page(
            11,
            "Part Number Package Packing\n\
             EX-OUT-TO263 TO-263 Tube\n\
             EX-OUT-SOT223 SOT-223 Reel\n\
             EX-OUT-SC70 SC-70 Reel\n\
             EX-OUT-SOD123 SOD-123 Reel\n\
             EX-SOT89-5 SOT89-5 Reel\n\
             EX-SO-8 SO-8 Reel\n\
             EX-TFBGA-24 TFBGA-24 Tray",
        );

        for (part, expected, text, ord_page, draft_code, draft_pins) in [
            (
                "Texas Instruments LM7805CT/NOPB",
                "LM7805CT/NOPB",
                &p23_ti_to220,
                23,
                "TO-220 (NDE)",
                3,
            ),
            (
                "Texas Instruments LM7805MP/NOPB",
                "LM7805MP/NOPB",
                &p23_ti_to220,
                23,
                "SOT-223",
                4,
            ),
            (
                "Texas Instruments LM7805S/NOPB",
                "LM7805S/NOPB",
                &p23_ti_to220,
                23,
                "TO-263",
                3,
            ),
            (
                "Texas Instruments TPS7A2033PDBVR",
                "TPS7A2033PDBVR",
                &p45_ti_sot23,
                45,
                "SOT-23 (DBV)",
                5,
            ),
            (
                "Example EX-TO263-3",
                "EX-TO263-3",
                &p10_explicit_pins,
                10,
                "TO-263",
                3,
            ),
            (
                "Example EX-SC70-6",
                "EX-SC70-6",
                &p10_explicit_pins,
                10,
                "SC-70-6",
                6,
            ),
            (
                "Example EX-SOD123-2",
                "EX-SOD123-2",
                &p10_explicit_pins,
                10,
                "SOD-123",
                2,
            ),
            (
                "Example EX-OUT-TO263",
                "EX-OUT-TO263",
                &p11_outline_only,
                11,
                "TO-263",
                3,
            ),
            (
                "Example EX-OUT-SOT223",
                "EX-OUT-SOT223",
                &p11_outline_only,
                11,
                "SOT-223",
                4,
            ),
            (
                "Example EX-OUT-SC70",
                "EX-OUT-SC70",
                &p11_outline_only,
                11,
                "SC-70",
                5,
            ),
            (
                "Example EX-OUT-SOD123",
                "EX-OUT-SOD123",
                &p11_outline_only,
                11,
                "SOD-123",
                2,
            ),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "doc.pdf".into();
            st.pages.ordering = ord_page;
            st.code = draft_code.into();
            st.terminals = draft_pins;
            let dec = number_decision(&st, text, ord_page);
            assert!(
                single_verified(&dec).is_some(),
                "expected {part} against {draft_code} ({draft_pins}-pin) to auto-verify without false conflict: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st, dec);
            assert_eq!(st.mpn, expected);
            assert!(st.review_notes.is_empty());
        }

        // 4. Negative controls: true pin-count or package-family mismatches MUST still block.
        for (part, text, ord_page, draft_code, draft_pins) in [
            (
                "Texas Instruments LM7805MISMATCH/NOPB",
                &p23_ti_to220,
                23,
                "TO-220-3",
                3,
            ),
            (
                "Texas Instruments TPS7A2033BAD3R",
                &p45_ti_sot23,
                45,
                "SOT-23-5",
                5,
            ),
            ("Example EX-SOT89-5", &p11_outline_only, 11, "SOT25", 5),
            ("Example EX-SO-8", &p11_outline_only, 11, "SOT25", 5),
            ("Example EX-TFBGA-24", &p11_outline_only, 11, "SOIC-8", 8),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "doc.pdf".into();
            st.pages.ordering = ord_page;
            st.code = draft_code.into();
            st.terminals = draft_pins;
            let dec = number_decision(&st, text, ord_page);
            assert!(
                single_verified(&dec).is_none(),
                "true mismatch {part} against {draft_code} ({draft_pins}-pin) must NOT auto-verify: {:?}",
                dec.candidates
            );
            assert!(
                dec.candidates[0]
                    .evidence
                    .iter()
                    .any(|e| e.location == PACKAGE_MISMATCH_LOCATION),
                "true mismatch {part} must carry PACKAGE_MISMATCH_LOCATION: {:?}",
                dec.candidates
            );
            let reqs = settle_number(&mut st, dec);
            let Some(Request::Decide { recommended, .. }) = reqs.first() else {
                return Err(format!("expected Decide for mismatch {part}, got {reqs:?}"));
            };
            assert!(
                recommended.is_empty(),
                "true mismatch {part} must emit empty recommended, got {recommended:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn checks_each_dependency_and_keeps_drafts_when_findings_repeat() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.part_draft = 5;
        let _ = replied(
            &mut state,
            "pub-check",
            String::new(),
            r#"{"/result/publishable":true,"/result/revision/id":5,"/result/publish_with/*/id":[2,4]}"#,
            None,
            false,
        );
        assert!(state.open.iter().any(|r| r.what == "pub-dependency"));
        for (id, code, n) in [(2, "footprint.mask_web", 14), (4, "pinout.unreviewed", 1)] {
            let view = format!(
                r#"{{"/result/publishable":true,"/result/revision/id":{id},"/result/findings/*/code":{},"/result/findings/*/message":{}}}"#,
                json(&vec![code; n]),
                json(&vec!["Check this"; n])
            );
            let _ = replied(
                &mut state,
                "pub-dependency",
                String::new(),
                &view,
                None,
                false,
            );
        }
        assert_eq!(state.review_cursor, 2);
        assert_eq!(state.review_findings.len(), 2);
        assert_eq!(state.review_findings[0].count, 14);
        assert_eq!(state.review_findings[1].draft, 4);
        let decision = publish_decision(&state);
        assert_eq!(decision.candidates[0].value, KEEP);
        assert!(
            decision.candidates[0]
                .evidence
                .iter()
                .any(|e| e.reference == "pinout.unreviewed")
        );
        assert_eq!(decision.candidates[1].value, PUBLISH);
        state.review_findings.clear();
        assert_eq!(publish_decision(&state).candidates[0].value, PUBLISH);
        assert!(publish_decision(&state).candidates[1].evidence.is_empty());
        state.flag(
            "pin.electrical_conflict",
            Some("6".into()),
            "Check drive".into(),
        );
        assert_eq!(publish_decision(&state).candidates[0].value, KEEP);
        Ok(())
    }

    #[test]
    fn image_only_title_page_offers_visual_mpn_and_maker_confirmation_instead_of_dropping_part()
    -> Result<(), String> {
        let mut state = crate::tests::started("GenericCorp LED-2812V")?;
        state.pages.document = "scanned.pdf".into();
        state.pages.ordering = 0;

        // 1. Image-only title page (`=== page 1 ===\n\n`) must offer visual MPN confirmation
        // instead of ending unpublished with 0 Parts via `number_none`.
        let reqs = replied(
            &mut state,
            "pub-read",
            "blob:p1".into(),
            r#"{"/text":"=== page 1 ===\n\n"}"#,
            None,
            false,
        );
        assert!(state.number_page_blind);
        assert!(
            state
                .review_notes
                .iter()
                .any(|n| n.code == "part.number.visual_only"),
            "{:?}",
            state.review_notes
        );
        let Some(Request::Decide { decision, .. }) = reqs.first() else {
            return Err(format!(
                "expected Request::Decide for visual MPN, got {reqs:?}"
            ));
        };
        assert_eq!(decision.id, "part/number");
        assert_eq!(decision.candidates[0].value, "LED-2812V");
        assert_eq!(decision.status, Status::Person);

        // 2. Model-read maker on an image-only page is offered for visual confirmation
        // rather than rejected against empty text.
        state.asking = None;
        state.mpn = "LED-2812V".into();
        state.maker.name = "GenericCorp".into();
        state.maker.page = 1;
        state.maker.quote = "GenericCorp Optoelectronics".into();
        let maker_reqs = maker_cited(&mut state, "=== page 1 ===\n\n");
        assert!(
            state
                .review_notes
                .iter()
                .any(|n| n.code == "part.manufacturer.visual_only"),
            "{:?}",
            state.review_notes
        );
        let Some(Request::Decide {
            decision: maker_dec,
            ..
        }) = maker_reqs.first()
        else {
            return Err(format!(
                "expected Request::Decide for visual maker, got {maker_reqs:?}"
            ));
        };
        assert_eq!(maker_dec.id, "part/manufacturer");
        assert_eq!(maker_dec.candidates[0].value, "GenericCorp");
        assert_eq!(maker_dec.status, Status::Person);
        Ok(())
    }

    #[test]
    fn truncated_large_component_check_groups_findings_and_reaches_part_publish()
    -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("SC0914(7)")?;
        state.open.clear();
        state.mpn = "SC0914(7)".into();
        state.manufacturer = "Raspberry Pi".into();
        state.root_id = 25;
        state.part_draft = 30;
        let reqs = ask(&mut state, "pub-check", Phase::Checks);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected pub-check call".into());
        };
        // Part draft 30 is publishable with footprint draft 28 and component draft 25.
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:part".into(),
                view: r#"{"/result/publishable":true,"/result/revision/kind":"part","/result/revision/id":30,"/result/revision/revision":1,"/result/publish_with/*/id":[28,25],"/result/publish_with/*/kind":["footprint","component"],"/result/publish_with/*/revision":[2,2]}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Footprint draft 28: 52 mask-web warnings (fits without cut).
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected footprint pub-dependency call".into());
        };
        let fp_view = format!(
            r#"{{"/result/publishable":true,"/result/revision/id":28,"/result/findings/*/code":{},"/result/findings/*/message":{}}}"#,
            json(&vec!["footprint.mask_web"; 52]),
            json(&vec!["Pad pair mask web is 0.0984 mm, below 0.13 mm."; 52])
        );
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:fp".into(),
                view: fp_view,
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Component draft 25: 186 unspecified_drive + 1 pinout.unreviewed -> cut = true!
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected component pub-dependency call".into());
        };
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:215".into(),
                view: r#"{"/result/publishable":true}"#.into(),
                cut: true,
                revision: None,
                refusal: None,
            },
        )?;
        // Step 1: plugin reads compact metadata from held blob:215.
        let [Request::Data { id, file, want }] = reqs.as_slice() else {
            return Err(format!(
                "expected pub-check-meta Request::Data, got {reqs:?}"
            ));
        };
        assert_eq!(file, "blob:215");
        assert!(want.contains(&"/result/publishable".to_string()));
        assert!(!want.iter().any(|w| w.contains("findings")));
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:215".into(),
                view: r#"{"/result/publishable":true,"/result/revision/kind":"component","/result/revision/id":25,"/result/revision/revision":2}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Step 2: plugin reads codes + blocks (187 items, no messages).
        let [Request::Data { id, file, want }] = reqs.as_slice() else {
            return Err(format!(
                "expected pub-check-codes Request::Data, got {reqs:?}"
            ));
        };
        assert_eq!(file, "blob:215");
        assert_eq!(
            want,
            &[
                "/result/findings/*/code".to_string(),
                "/result/findings/*/blocks".to_string()
            ]
        );
        let mut codes = vec!["function.drive_unspecified"; 186];
        codes.push("pinout.unreviewed");
        let blocks: Vec<Option<&str>> = vec![None; 187];
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:215".into(),
                view: format!(
                    r#"{{"/result/findings/*/code":{},"\/result\/findings\/*\/blocks":{}}}"#,
                    json(&codes),
                    json(&blocks)
                )
                .replace(r#"\/"#, "/"),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Step 3: plugin reads ONLY the 2 representative example messages (indices 0 and 186).
        let [Request::Data { id, file, want }] = reqs.as_slice() else {
            return Err(format!(
                "expected pub-check-examples Request::Data, got {reqs:?}"
            ));
        };
        assert_eq!(file, "blob:215");
        assert_eq!(
            want,
            &[
                "/result/findings/0/message".to_string(),
                "/result/findings/186/message".to_string(),
            ]
        );
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:215".into(),
                view: r#"{"/result/findings/0/message":"GPIO0: function ‘UART0 TX’ has unspecified drive.","/result/findings/186/message":"57 imported terminals have not been reviewed yet."}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Check scan cleared cleanly and workflow advances to pub-report -> pub-review -> part.publish!
        assert!(state.check_scan.is_none());
        let [Request::Call { id, entry, .. }] = reqs.as_slice() else {
            return Err(format!("expected pub-report call, got {reqs:?}"));
        };
        assert_eq!(entry, "assist.review_report");
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:report".into(),
                view: String::new(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        let [Request::Call { id, entry, .. }] = reqs.as_slice() else {
            return Err(format!("expected pub-review call, got {reqs:?}"));
        };
        assert_eq!(entry, "library.review_check");
        let (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:rev".into(),
                view: r#"{"/accepted":true,"/problems":[]}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        let [Request::Decide { decision, .. }] = reqs.as_slice() else {
            return Err(format!(
                "expected part.publish Request::Decide, got {reqs:?}"
            ));
        };
        assert_eq!(decision.kind, KIND_PUBLISH);
        assert_eq!(decision.candidates[0].value, KEEP);
        assert_eq!(decision.candidates[1].value, PUBLISH);
        assert_eq!(state.review_findings.len(), 3);
        assert!(
            state
                .review_findings
                .iter()
                .any(|f| f.draft == 28 && f.code == "footprint.mask_web" && f.count == 52)
        );
        assert!(state.review_findings.iter().any(|f| f.draft == 25
            && f.code == "function.drive_unspecified"
            && f.count == 186
            && f.example.contains("GPIO0")));
        assert!(state.review_findings.iter().any(|f| f.draft == 25
            && f.code == "pinout.unreviewed"
            && f.count == 1
            && f.example.contains("57 imported terminals")));
        Ok(())
    }

    #[test]
    fn paged_check_scan_preserves_late_blocking_finding_when_codes_are_also_cut()
    -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("BIG-FPGA")?;
        state.open.clear();
        state.mpn = "BIG-FPGA".into();
        state.manufacturer = "Example".into();
        state.part_draft = 10;
        state.publish_with = vec![20];
        state.review_cursor = 0;

        // 199 non-blocking warnings + 1 blocking finding at index 199.
        let total = 200usize;
        let reqs = ask(&mut state, "pub-dependency", Phase::Checks);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected pub-dependency call".into());
        };
        // Initial call is cut.
        let (mut state, mut reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:big".into(),
                view: "{}".into(),
                cut: true,
                revision: None,
                refusal: None,
            },
        )?;
        // Meta says publishable: false.
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("expected pub-check-meta".into());
        };
        (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:big".into(),
                view: r#"{"/result/publishable":false,"/result/revision/kind":"component","/result/revision/id":20,"/result/revision/revision":1}"#.into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        // Wildcard codes+blocks is ALSO cut -> must switch to indexed pub-check-page!
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("expected pub-check-codes".into());
        };
        (state, reqs) = step(
            Some(state),
            Event::Reply {
                id: *id,
                handle: "blob:big".into(),
                view: "{}".into(),
                cut: true,
                revision: None,
                refusal: None,
            },
        )?;
        // Serve indexed pages of findings 0..200 until pub-check-examples arrives.
        let mut pages = 0usize;
        loop {
            let [Request::Data { id, want, .. }] = reqs.as_slice() else {
                return Err(format!("expected Request::Data, got {reqs:?}"));
            };
            if want.iter().any(|w| w.ends_with("/message")) {
                // Blocking group must be requested first (index 199), plus warning example (index 0).
                assert!(
                    want.contains(&"/result/findings/199/message".to_string()),
                    "{want:?}"
                );
                assert!(
                    want.contains(&"/result/findings/0/message".to_string()),
                    "{want:?}"
                );
                let (next_state, next_reqs) = step(
                    Some(state),
                    Event::Reply {
                        id: *id,
                        handle: "blob:big".into(),
                        view: r#"{"/result/findings/0/message":"GPIO0 unspecified drive.","/result/findings/199/message":"Pin 57 is missing a terminal number."}"#.into(),
                        cut: false,
                        revision: None,
                        refusal: None,
                    },
                )?;
                state = next_state;
                reqs = next_reqs;
                break;
            }
            pages += 1;
            let mut reply_map: BTreeMap<String, Option<&str>> = BTreeMap::new();
            for pointer in want {
                if let Some(rest) = pointer.strip_prefix("/result/findings/") {
                    if let Some(idx_str) = rest.strip_suffix("/code")
                        && let Ok(idx) = idx_str.parse::<usize>()
                        && idx < total
                    {
                        let code = if idx == 199 {
                            "pin.missing_number"
                        } else {
                            "function.drive_unspecified"
                        };
                        reply_map.insert(pointer.clone(), Some(code));
                    } else if let Some(idx_str) = rest.strip_suffix("/blocks")
                        && let Ok(idx) = idx_str.parse::<usize>()
                        && idx < total
                    {
                        let blocks = (idx == 199).then_some("publish");
                        reply_map.insert(pointer.clone(), blocks);
                    }
                }
            }
            let (next_state, next_reqs) = step(
                Some(state),
                Event::Reply {
                    id: *id,
                    handle: "blob:big".into(),
                    view: json(&reply_map),
                    cut: false,
                    revision: None,
                    refusal: None,
                },
            )?;
            state = next_state;
            reqs = next_reqs;
        }
        assert!(
            pages >= 7,
            "expected paged reads across 200 findings, got {pages}"
        );
        assert!(state.check_scan.is_none());
        // Must surface the late blocking finding rather than treating the draft as publishable!
        assert!(
            state.stages.iter().any(|s| {
                s.stage == crate::Stage::Publish.name()
                    && s.reason.contains("pin.missing_number")
                    && s.reason.contains("Pin 57 is missing a terminal number.")
            }),
            "{:?}",
            state.stages
        );
        let _ = reqs;
        Ok(())
    }

    #[test]
    fn truncated_check_without_handle_fails_closed() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.part_draft = 5;
        let _ = replied(&mut state, "pub-check", String::new(), "{}", None, true);
        assert!(
            state.stages.iter().any(|s| s
                .reason
                .contains("The complete draft checks could not be read")),
            "{:?}",
            state.stages
        );
        Ok(())
    }

    fn page_text(number: u32, text: &str) -> String {
        format!("=== page {number} ===\n{text}\n")
    }

    #[test]
    fn a2_non_ascii_hyphen_matches_and_stores_ascii() -> Result<(), String> {
        // 0188 AT28C256-15PU (p. 29 prints U+2011 non-breaking hyphen).
        let at_text = page_text(
            29,
            "Table 9-1 Ordering Information\nOrdering Code  Package  Speed\nAT28C256\u{2011}15PU  28P6  150ns\n",
        );
        let mut st_at = crate::tests::started("Microchip Technology AT28C256-15PU")?;
        st_at.pages.ordering = 29;
        let dec_at = number_decision(&st_at, &at_text, 29);
        assert_eq!(
            dec_at.candidates.len(),
            1,
            "expected 1 candidate: {dec_at:?}"
        );
        assert_eq!(
            dec_at.candidates[0].value, "AT28C256-15PU",
            "must store canonical ASCII hyphen"
        );

        // 0046 SRV05-4MR6T1G (p. 1 prints U+2212 minus sign).
        let srv_text = page_text(
            1,
            "ORDERING INFORMATION\nDevice  Package  Shipping\nSRV05\u{2212}4MR6T1G  TSOP-6  Tape & Reel\n",
        );
        let mut st_srv = crate::tests::started("onsemi SRV05-4MR6T1G")?;
        st_srv.pages.ordering = 1;
        let dec_srv = number_decision(&st_srv, &srv_text, 1);
        assert_eq!(
            dec_srv.candidates.len(),
            1,
            "expected 1 candidate: {dec_srv:?}"
        );
        assert_eq!(
            dec_srv.candidates[0].value, "SRV05-4MR6T1G",
            "must store canonical ASCII hyphen"
        );

        // Negative control: wrong suffix AT28C256-99PU must still be refused.
        let mut st_bad = crate::tests::started("Microchip Technology AT28C256-99PU")?;
        st_bad.pages.ordering = 29;
        let dec_bad = number_decision(&st_bad, &at_text, 29);
        assert!(
            dec_bad.candidates.is_empty(),
            "non-printed code AT28C256-99PU must still be refused: {dec_bad:?}"
        );
        Ok(())
    }

    #[test]
    fn a3_winbond_density_column_not_identity_and_diodes_dual_subcolumn() -> Result<(), String> {
        // 0204 W25Q32JVSSIQ (p. 78 exact text from Winbond datasheet).
        let winbond_p78 = page_text(
            78,
            "11.1 Valid Part Numbers and Top Side Marking\n\
             PACKAGE TYPE DENSITY PRODUCT NUMBER TOP SIDE MARKING\n\
             SN\n\
             SOIC-8 150mil 32M-bit W25Q32JVSNIQ\n\
             W25Q32JVSNJQ\n\
             25Q32JVNIQ\n\
             SS\n\
             SOIC-8 208-mil 32M-bit W25Q32JVSSIQ\n\
             W25Q32JVSSJQ\n\
             25Q32JVSIQ\n",
        );
        let mut st_wb = crate::tests::started("Winbond W25Q32JVSSIQ")?;
        st_wb.pages.ordering = 78;
        st_wb.code = "SOIC-8".into();
        st_wb.terminals = 8;
        let dec_wb = number_decision(&st_wb, &winbond_p78, 78);
        assert!(
            dec_wb.candidates.iter().any(|c| c.value == "W25Q32JVSSIQ"),
            "W25Q32JVSSIQ must be offered as verified identity, got: {dec_wb:?}"
        );
        assert!(
            !dec_wb.candidates.iter().any(|c| c.value == "32M-bit"),
            "density column 32M-bit must NEVER be classified as identity: {dec_wb:?}"
        );
        assert!(
            single_verified(&dec_wb).is_some(),
            "W25Q32JVSSIQ should verify cleanly as identity: {dec_wb:?}"
        );

        // Negative control: asking for density "32M-bit" must never auto-settle as identity.
        let mut st_dens = crate::tests::started("Winbond 32M-bit")?;
        st_dens.pages.ordering = 78;
        let dec_dens = number_decision(&st_dens, &winbond_p78, 78);
        assert!(
            single_verified(&dec_dens).is_none(),
            "density token 32M-bit must never verify as orderable MPN: {dec_dens:?}"
        );

        // 1143 AP3012KTR-G1 (p. 7 exact text from Diodes Incorporated datasheet).
        let diodes_p7 = page_text(
            7,
            "Ordering Information\n\
             Part Number  Marking ID\n\
             Package  Temperature\n\
             Range\n\
             Packing\n\
             RoHS\n\
             Compliant\n\
             RoHS\n\
             Compliant and\n\
             Green\n\
             RoHS\n\
             Compliant\n\
             RoHS\n\
             Compliant\n\
             and Green\n\
             Qty. Carrier\n\
             AP3012KTR-E1  AP3012KTR-G1  E6B  G6B  SOT-23-5  -40 to +85ºC  3000pcs  Tape & Reel\n",
        );
        let mut st_ap = crate::tests::started("Diodes Incorporated AP3012KTR-G1")?;
        st_ap.pages.ordering = 7;
        st_ap.code = "SOT-23-5".into();
        st_ap.terminals = 5;
        let dec_ap = number_decision(&st_ap, &diodes_p7, 7);
        assert!(
            dec_ap.candidates.iter().any(|c| c.value == "AP3012KTR-G1"),
            "AP3012KTR-G1 must be recognized as an orderable identity: {dec_ap:?}"
        );
        assert!(
            single_verified(&dec_ap).is_some(),
            "AP3012KTR-G1 must verify cleanly, not be misread as marking of E1: {dec_ap:?}"
        );

        // Negative control: marking-only token "E6B" must NOT verify as identity.
        let mut st_mark = crate::tests::started("Diodes Incorporated E6B")?;
        st_mark.pages.ordering = 7;
        let dec_mark = number_decision(&st_mark, &diodes_p7, 7);
        assert!(
            single_verified(&dec_mark).is_none(),
            "marking token E6B must still be rejected as direct verified identity: {dec_mark:?}"
        );
        Ok(())
    }

    #[test]
    fn d4_settled_manufacturer_prefix_stripped_from_order_code() -> Result<(), String> {
        let memsic_p1 = page_text(1, "MEMSIC MMC5603NJ Rev A\n3-Axis Magnetic Sensor\n");
        let mut st = crate::tests::started("MEMSIC MMC5603NJ")?;
        st.pages.ordering = 1;
        let dec = number_decision(&st, &memsic_p1, 1);
        let _ = settle_number(&mut st, dec);
        // Simulate maker settling on "MEMSIC" (printed on page 1).
        let maker_dec = Decision {
            id: "part/manufacturer".into(),
            kind: KIND_MAKER.into(),
            question: "Who makes MMC5603NJ?".into(),
            candidates: vec![Candidate {
                value: "MEMSIC".into(),
                title: "MEMSIC, as page 1 prints it".into(),
                evidence: vec![on_page(&st, 1, "page text", "MEMSIC")],
            }],
            answer: None,
            status: Status::Person,
        };
        let _ = settle_maker(&mut st, maker_dec, "rule:printed-on-page");
        assert_eq!(st.manufacturer, "MEMSIC");
        assert_eq!(
            st.mpn, "MMC5603NJ",
            "settled manufacturer prefix must be stripped from stored MPN"
        );

        // Negative controls for D4: unrelated maker prefix must not alter MPN,
        // and maker-only string with no digit remainder must not strip to empty.
        assert_eq!(
            strip_manufacturer_prefix("STM32F405RGT6", "STMicroelectronics"),
            "STM32F405RGT6"
        );
        assert_eq!(strip_manufacturer_prefix("MEMSIC", "MEMSIC"), "MEMSIC");
        assert_eq!(
            strip_manufacturer_prefix("TI Sensor", "TI"),
            "TI Sensor",
            "remainder without digit must not be stripped into a non-MPN word"
        );
        Ok(())
    }

    #[test]
    fn a3_custom_mpn_submission_verified_strictly_against_page_and_package() -> Result<(), String> {
        let page = page_text(
            78,
            "11.1 Valid Part Numbers and Top Side Marking\n\
             PACKAGE TYPE DENSITY PRODUCT NUMBER TOP SIDE MARKING\n\
             SOIC-8 208-mil 32M-bit W25Q32JVSSIQ 25Q32JVSIQ\n\
             WSON-8 6x5mm 32M-bit W25Q32JVZPIQ 25Q32JVPIQ\n",
        );
        let mut st = crate::tests::started("Winbond W25Q32JV")?;
        st.pages.document = "w25q32.pdf".into();
        st.pages.ordering = 78;
        st.code = "SOIC-8".into();
        st.terminals = 8;
        st.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Which words?".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });

        // 1. Positive: exact printed compatible order code submitted directly settles cleanly.
        let reqs = answered_by(
            &mut st,
            "pub-number",
            r#"{"value":"W25Q32JVSSIQ"}"#,
            "agent",
        );
        assert!(
            reqs.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_text")
            ),
            "custom MPN must trigger strict page verification: {reqs:?}"
        );
        let verified_reqs = verify_custom_mpn(&mut st, &page);
        assert_eq!(st.mpn, "W25Q32JVSSIQ");
        let rec = verified_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded custom MPN decision")?;
        assert_eq!(rec.answer.as_ref().map(|a| a.by.as_str()), Some("agent"));

        // 2. Strict negative controls: non-printed code, density token, marking token,
        // and incompatible-package code (WSON-8 for SOIC-8 draft) MUST all be refused!
        for bad in ["W25Q32JVFAKE", "32M-bit", "25Q32JVSIQ", "W25Q32JVZPIQ"] {
            st.mpn.clear();
            st.asking = Some(Decision {
                id: "part/number".into(),
                kind: KIND_NUMBER.into(),
                question: "Which words?".into(),
                candidates: Vec::new(),
                answer: None,
                status: Status::Person,
            });
            st.custom_mpn = bad.into();
            st.custom_mpn_actor = "agent".into();
            let bad_reqs = verify_custom_mpn(&mut st, &page);
            assert!(
                st.mpn.is_empty(),
                "invalid custom MPN {bad:?} must be refused, not settled"
            );
            assert!(
                bad_reqs.iter().any(|r| matches!(r, Request::Decide { .. })),
                "refused custom MPN {bad:?} must re-open pub-number decision: {bad_reqs:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a1_composed_scheme_accepts_stm32_6n138_and_rt9080_with_derivation_provenance()
    -> Result<(), String> {
        // 1. 0489: STMicroelectronics STM32F072CBT6 (p. 124 ordering information scheme)
        let stm32_p124 = page_text(
            124,
            "7 Ordering information scheme\n\
             Example: STM32 F 072 C B T 6\n\
             Device family\n\
             STM32 = ARM-based 32-bit microcontroller\n\
             Product type\n\
             F = General-purpose\n\
             Device subfamily\n\
             072 = STM32F072xx\n\
             Pin count\n\
             C = 48/49 pins\n\
             R = 64 pins\n\
             Flash memory size\n\
             8 = 64 Kbytes\n\
             B = 128 Kbytes\n\
             Package\n\
             T = LQFP\n\
             U = UFQFPN\n\
             Temperature range\n\
             6 = Industrial temperature range, -40 to 85 °C\n\
             Packing\n\
             TR = tape and reel\n\
             xxx = programmed parts\n",
        );
        let mut st = crate::tests::started("STMicroelectronics STM32F072CBT6")?;
        st.sheets = vec![crate::Sheet {
            title: "stm32f072.pdf".into(),
            pages: 128,
        }];
        st.pages.document = "stm32f072.pdf".into();
        st.pages.ordering = 124;
        st.code = "LQFP48".into();
        st.terminals = 48;
        let read_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            stm32_p124.as_str(),
        )]));
        // Step through pub-read: since p. 124 is an ordering scheme, it must NOT end unpublished
        // with 0 Parts — it must open `pub-number` so composed segments can be submitted.
        let mut reqs = replied(
            &mut st,
            "pub-read",
            "blob:p124".into(),
            &read_view,
            None,
            false,
        );
        // Follow any whole-doc search pages if still searching.
        while st.phase == Phase::PartNumber && st.open.iter().any(|o| o.what == "pub-more") {
            let empty_view = crate::json(&alloc::collections::BTreeMap::from([(
                "/text",
                page_text(
                    st.number_page,
                    "Unrelated page content without order code.\n",
                )
                .as_str(),
            )]));
            st.open.clear();
            reqs = replied(
                &mut st,
                "pub-more",
                "blob:more".into(),
                &empty_view,
                None,
                false,
            );
        }
        assert!(
            reqs.iter().any(
                |r| matches!(r, Request::Decide { decision, .. } if decision.kind == KIND_NUMBER)
            ),
            "ordering-scheme page must open pub-number decision instead of aborting via number_none: {reqs:?}"
        );
        let scheme_answer = r#"{
            "value": "STM32F072CBT6",
            "scheme": {
                "segments": [
                    {"text": "STM32", "quote": "STM32 = ARM-based 32-bit microcontroller", "meaning": "Device family"},
                    {"text": "F", "quote": "F = General-purpose", "meaning": "Product type"},
                    {"text": "072", "quote": "072 = STM32F072xx", "meaning": "Subfamily"},
                    {"text": "C", "quote": "C = 48/49 pins", "meaning": "Pin count"},
                    {"text": "B", "quote": "B = 128 Kbytes", "meaning": "Flash size"},
                    {"text": "T", "quote": "T = LQFP", "meaning": "Package"},
                    {"text": "6", "quote": "6 = Industrial temperature range, -40 to 85 °C", "meaning": "Temperature"}
                ]
            }
        }"#;
        let verify_reqs = answered_by(&mut st, "pub-number", scheme_answer, "agent");
        assert!(
            st.open.iter().any(|o| o.what == "pub-verify-scheme"),
            "scheme submission must trigger pub-verify-scheme verification: {verify_reqs:?}"
        );
        st.open.clear();
        let settled_reqs = replied(
            &mut st,
            "pub-verify-scheme",
            "blob:p124".into(),
            &read_view,
            None,
            false,
        );
        assert_eq!(st.mpn, "STM32F072CBT6");
        let rec = settled_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or_else(|| {
                format!("expected recorded composed part.number decision: {settled_reqs:?}")
            })?;
        let ans = rec
            .answer
            .as_ref()
            .ok_or("expected answer on part.number")?;
        assert_eq!(ans.value, "STM32F072CBT6");
        assert_eq!(ans.by, "composed_from_scheme");
        let cand = rec
            .candidates
            .iter()
            .find(|c| c.value == "STM32F072CBT6")
            .ok_or("expected composed candidate with derivation evidence")?;
        assert!(
            cand.evidence.len() >= 7,
            "derivation provenance must record every segment (segment, quote, page): {:?}",
            cand.evidence
        );
        assert!(cand.evidence.iter().all(|e| e.page == 124));

        // 2. 0235: Broadcom 6N138-000E (p. 3 part number + option column)
        let broadcom_p3 = page_text(
            3,
            "Ordering Information\n\
             To order, choose a part number from the part number column and combine with the desired option from the option column to form an order entry.\n\
             Part Number  Option  Package  Packing\n\
             6N138 / 6N139  -000E (RoHS)  300 mil DIP-8  50 per tube\n",
        );
        let mut st2 = crate::tests::started("Broadcom 6N138-000E")?;
        st2.pages.document = "6n138.pdf".into();
        st2.pages.ordering = 3;
        st2.code = "DIP-8".into();
        st2.terminals = 8;
        st2.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let broadcom_ans = r#"{
            "value": "6N138-000E",
            "segments": [
                {"text": "6N138", "quote": "6N138 / 6N139"},
                {"text": "-", "quote": ""},
                {"text": "000E", "quote": "-000E (RoHS)"}
            ]
        }"#;
        let _ = answered_by(&mut st2, "pub-number", broadcom_ans, "agent");
        assert!(st2.open.iter().any(|o| o.what == "pub-verify-scheme"));
        let b_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            broadcom_p3.as_str(),
        )]));
        let b_reqs = replied(
            &mut st2,
            "pub-verify-scheme",
            "blob:p3".into(),
            &b_view,
            None,
            false,
        );
        assert_eq!(st2.mpn, "6N138-000E");
        assert!(
            b_reqs.iter().any(|r| matches!(r, Request::Record { decisions } if decisions.iter().any(|d| d.answer.as_ref().is_some_and(|a| a.by == "composed_from_scheme")))),
            "6N138-000E must record composed_from_scheme provenance: {b_reqs:?}"
        );

        // 3. 0292: Richtek RT9080-33GJ5 (p. 1 ordering key, including Unicode hyphen normalization)
        let richtek_p1 = page_text(
            1,
            "Ordering Information\n\
             RT9080-xxGJ5\n\
             Package Type\n\
             J5 : TSOT-23-5\n\
             Lead Plating System\n\
             G : Green (Halogen Free and Pb Free)\n\
             Output Voltage\n\
             33 : 3.3V\n",
        );
        let mut st3 = crate::tests::started("Richtek RT9080\u{2011}33GJ5")?;
        st3.pages.document = "rt9080.pdf".into();
        st3.pages.ordering = 1;
        st3.code = "TSOT-23-5".into();
        st3.terminals = 5;
        st3.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let richtek_ans = r#"{
            "value": "RT9080-33GJ5",
            "segments": [
                {"text": "RT9080", "quote": "RT9080-xxGJ5"},
                {"text": "-", "quote": ""},
                {"text": "33", "quote": "33 : 3.3V"},
                {"text": "G", "quote": "G : Green (Halogen Free and Pb Free)"},
                {"text": "J5", "quote": "J5 : TSOT-23-5"}
            ]
        }"#;
        let _ = answered_by(&mut st3, "pub-number", richtek_ans, "agent");
        assert!(st3.open.iter().any(|o| o.what == "pub-verify-scheme"));
        let r_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            richtek_p1.as_str(),
        )]));
        let _ = replied(
            &mut st3,
            "pub-verify-scheme",
            "blob:p1".into(),
            &r_view,
            None,
            false,
        );
        assert_eq!(st3.mpn, "RT9080-33GJ5");
        Ok(())
    }

    #[test]
    fn rc3_a1_refuses_lm393n7_and_bss138_7_7_complete_code_tables_and_substrings()
    -> Result<(), String> {
        // 1. 2412 LM393 p. 7 (complete-code ordering table; prints LM393NG, never LM393N as a word):
        //    LM393N + 7 = LM393N7 MUST be strictly refused!
        let lm393_p7 = page_text(
            7,
            "LM393, LM393E, LM293\n7\nORDERING INFORMATION\n\
             Device Operating Temperature Range Package Shipping\n\
             LM393DG 0 °C to +70 °C SOIC-8 98 Units / Rail\n\
             LM393NG 0 °C to +70 °C PDIP-8 50 Units / Rail\n",
        );
        let mut st_lm = crate::tests::started("onsemi LM393N7")?;
        st_lm.pages.document = "lm393.pdf".into();
        st_lm.pages.ordering = 7;
        st_lm.code = "PDIP-8".into();
        st_lm.terminals = 8;
        st_lm.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let lm_payload = r#"{
            "value": "LM393N7",
            "scheme": {
                "segments": [
                    {"text": "LM393N", "quote": "LM393N", "page": 7},
                    {"text": "7", "quote": "7", "page": 7}
                ]
            }
        }"#;
        let _ = answered_by(&mut st_lm, "pub-number", lm_payload, "agent");
        let lm_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            lm393_p7.as_str(),
        )]));
        let lm_reqs = replied(
            &mut st_lm,
            "pub-verify-scheme",
            "blob:p7".into(),
            &lm_view,
            None,
            false,
        );
        assert!(
            st_lm.mpn.is_empty() && lm_reqs.iter().any(|r| matches!(r, Request::Decide { .. })),
            "made-up LM393N7 from complete-code table p.7 must be refused: mpn={} reqs={lm_reqs:?}",
            st_lm.mpn
        );

        // 2. 1479 BSS138 p. 1 (complete-code ordering table; prints BSS138-7-F, BSS138-13-F):
        //    BSS138-7 + -7 = BSS138-7-7 MUST be strictly refused!
        let bss_p1 = page_text(
            1,
            "BSS138\nMechanical Data\nPackage: SOT23\nWeight: 0.008 grams\n\
             Ordering Information (Note 4)\n\
             Part Number Package Packing Qty. Carrier\n\
             BSS138-7-F SOT23 (Standard) 3000 Tape & Reel\n\
             BSS138-13-F SOT23 (Standard) 10000 Tape & Reel\n",
        );
        let mut st_bss = crate::tests::started("Diodes Incorporated BSS138-7-7")?;
        st_bss.pages.document = "bss138.pdf".into();
        st_bss.pages.ordering = 1;
        st_bss.code = "SOT-23".into();
        st_bss.terminals = 3;
        st_bss.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let bss_payload = r#"{
            "value": "BSS138-7-7",
            "scheme": {
                "segments": [
                    {"text": "BSS138-7", "quote": "BSS138-7", "page": 1},
                    {"text": "-7", "quote": "-7", "page": 1}
                ]
            }
        }"#;
        let _ = answered_by(&mut st_bss, "pub-number", bss_payload, "agent");
        let bss_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            bss_p1.as_str(),
        )]));
        let bss_reqs = replied(
            &mut st_bss,
            "pub-verify-scheme",
            "blob:p1".into(),
            &bss_view,
            None,
            false,
        );
        assert!(
            st_bss.mpn.is_empty() && bss_reqs.iter().any(|r| matches!(r, Request::Decide { .. })),
            "made-up BSS138-7-7 from complete-code table p.1 must be refused: mpn={} reqs={bss_reqs:?}",
            st_bss.mpn
        );

        // 3. Even on a true scheme page, a partial substring quote ("LM393N" inside "LM393NG")
        //    and a bare non-meaning quote ("7") MUST be rejected by quote boundaries & row check!
        assert!(!quote_verbatim_on_page("LM393NG PDIP-8", "LM393N"));
        assert!(!quote_verbatim_on_page("BSS138-7-F SOT23", "BSS138-7"));
        assert!(!quote_verbatim_on_page("BSS138-7-F SOT23", "-7"));
        assert!(quote_verbatim_on_page(
            "-000E no option 300 mil",
            "-000E no option 300 mil"
        ));
        assert!(!segment_quote_is_scheme_row("7", "7", false));
        assert!(segment_quote_is_scheme_row(
            "000E",
            "-000E no option 300 mil",
            false
        ));
        assert!(segment_quote_is_scheme_row("J5", "J5: TSOT-23-5", false));
        Ok(())
    }

    #[test]
    fn a1_composed_scheme_strict_negative_controls() -> Result<(), String> {
        let stm32_p124 = page_text(
            124,
            "7 Ordering information scheme\n\
             STM32 = ARM-based 32-bit microcontroller\n\
             F = General-purpose\n\
             072 = STM32F072xx\n\
             C = 48/49 pins\n\
             R = 64 pins\n\
             B = 128 Kbytes\n\
             T = LQFP\n\
             H = LQFP-64\n\
             6 = Commercial and Industrial temperature range, -40 to 85 °C\n",
        );
        let prose_p5 = page_text(
            5,
            "2 Functional overview\n\
             The STM32 F 072 C B T 6 core runs at 48 MHz with internal oscillators.\n\
             It supports SPI, I2C, and USART interfaces.\n",
        );
        let run_case = |page_num: u32,
                        page_txt: &str,
                        payload: &str|
         -> Result<(State, Vec<Request>), String> {
            let mut st = crate::tests::started("STMicroelectronics STM32F072CBT6")?;
            st.pages.document = "stm32f072.pdf".into();
            st.pages.ordering = page_num;
            st.code = "LQFP48".into();
            st.terminals = 48;
            st.asking = Some(Decision {
                id: "part/number".into(),
                kind: KIND_NUMBER.into(),
                question: "Confirm part number".into(),
                candidates: Vec::new(),
                answer: None,
                status: Status::Person,
            });
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", page_txt)]));
            let reqs = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:p".into(),
                &view,
                None,
                false,
            );
            Ok((st, reqs))
        };

        // (a) Quote NOT printed on the page -> refused
        let (st_a, reqs_a) = run_case(
            124,
            &stm32_p124,
            r#"{"value":"STM32F072CBT6","segments":[
                {"text":"STM32","quote":"STM32 = FABRICATED QUOTE NOT ON PAGE"},
                {"text":"F","quote":"F = General-purpose"},
                {"text":"072","quote":"072 = STM32F072xx"},
                {"text":"C","quote":"C = 48/49 pins"},
                {"text":"B","quote":"B = 128 Kbytes"},
                {"text":"T","quote":"T = LQFP"},
                {"text":"6","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"}
            ]}"#,
        )?;
        assert!(st_a.mpn.is_empty(), "(a) unprinted quote must be refused");
        assert!(reqs_a.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (b) Segment text NOT present as a printed code token in its quote ("C" inside "Commercial") -> refused
        let (st_b, reqs_b) = run_case(
            124,
            &stm32_p124,
            r#"{"value":"STM32F072CBT6","segments":[
                {"text":"STM32","quote":"STM32 = ARM-based 32-bit microcontroller"},
                {"text":"F","quote":"F = General-purpose"},
                {"text":"072","quote":"072 = STM32F072xx"},
                {"text":"C","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"},
                {"text":"B","quote":"B = 128 Kbytes"},
                {"text":"T","quote":"T = LQFP"},
                {"text":"6","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"}
            ]}"#,
        )?;
        assert!(
            st_b.mpn.is_empty(),
            "(b) segment text not a token in quote must be refused"
        );
        assert!(reqs_b.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (c) Concatenation != requested MPN -> refused
        let (st_c, reqs_c) = run_case(
            124,
            &stm32_p124,
            r#"{"value":"STM32F072C8T6","segments":[
                {"text":"STM32","quote":"STM32 = ARM-based 32-bit microcontroller"},
                {"text":"F","quote":"F = General-purpose"},
                {"text":"072","quote":"072 = STM32F072xx"},
                {"text":"C","quote":"C = 48/49 pins"},
                {"text":"8","quote":"8 = 64 Kbytes"},
                {"text":"T","quote":"T = LQFP"},
                {"text":"6","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"}
            ]}"#,
        )?;
        assert!(
            st_c.mpn.is_empty(),
            "(c) concatenation mismatch vs requested MPN must be refused"
        );
        assert!(reqs_c.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (d) Piecing characters together from unrelated non-ordering prose -> refused
        let (st_d, reqs_d) = run_case(
            5,
            &prose_p5,
            r#"{"value":"STM32F072CBT6","segments":[
                {"text":"STM32","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"F","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"072","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"C","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"B","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"T","quote":"The STM32 F 072 C B T 6 core"},
                {"text":"6","quote":"The STM32 F 072 C B T 6 core"}
            ]}"#,
        )?;
        assert!(
            st_d.mpn.is_empty(),
            "(d) unrelated non-ordering prose must be refused"
        );
        assert!(reqs_d.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (e) Segment naming LQFP-64 while drafted package is 48-pin -> refused
        let (st_e, reqs_e) = run_case(
            124,
            &stm32_p124,
            r#"{"value":"STM32F072CBT6","segments":[
                {"text":"STM32","quote":"STM32 = ARM-based 32-bit microcontroller"},
                {"text":"F","quote":"F = General-purpose"},
                {"text":"072","quote":"072 = STM32F072xx"},
                {"text":"C","quote":"C = 48/49 pins"},
                {"text":"B","quote":"B = 128 Kbytes"},
                {"text":"T","quote":"H = LQFP-64"},
                {"text":"6","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"}
            ]}"#,
        )?;
        assert!(
            st_e.mpn.is_empty(),
            "(e) conflicting LQFP-64 segment for 48-pin draft must be refused"
        );
        assert!(reqs_e.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (e2) Explicit pin-count conflict even when segment token matches ("R = 64 pins" on 48-pin draft)
        let mut st_e2 = crate::tests::started("STMicroelectronics STM32F072RBT6")?;
        st_e2.pages.document = "stm32f072.pdf".into();
        st_e2.pages.ordering = 124;
        st_e2.code = "LQFP48".into();
        st_e2.terminals = 48;
        st_e2.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let _ = answered_by(
            &mut st_e2,
            "pub-number",
            r#"{"value":"STM32F072RBT6","segments":[
                {"text":"STM32","quote":"STM32 = ARM-based 32-bit microcontroller"},
                {"text":"F","quote":"F = General-purpose"},
                {"text":"072","quote":"072 = STM32F072xx"},
                {"text":"R","quote":"R = 64 pins"},
                {"text":"B","quote":"B = 128 Kbytes"},
                {"text":"T","quote":"T = LQFP"},
                {"text":"6","quote":"6 = Commercial and Industrial temperature range, -40 to 85 °C"}
            ]}"#,
            "agent",
        );
        let view124 = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            stm32_p124.as_str(),
        )]));
        let reqs_e2 = replied(
            &mut st_e2,
            "pub-verify-scheme",
            "blob:p124".into(),
            &view124,
            None,
            false,
        );
        assert!(
            st_e2.mpn.is_empty(),
            "(e2) 64-pin scheme segment on 48-pin draft must be refused"
        );
        assert!(reqs_e2.iter().any(|r| matches!(r, Request::Decide { .. })));

        // (f) Single-segment unverified blob -> refused
        let (st_f, _) = run_case(
            124,
            &stm32_p124,
            r#"{"value":"STM32F072CBT6","segments":[{"text":"STM32F072CBT6","quote":"7 Ordering information scheme"}]}"#,
        )?;
        assert!(
            st_f.mpn.is_empty(),
            "(f) single-segment blob must be refused"
        );

        Ok(())
    }

    #[test]
    fn a1_early_admissibility_flags_absent_non_scheme_ordering_page() -> Result<(), String> {
        // Negative/fail-fast: cited ordering page 50 is unrelated electrical prose with NEITHER
        // the requested MPN NOR an ordering-scheme table -> must surface immediate early card
        // right after "read" instead of proceeding into Phase::Package!
        let mut st = crate::tests::started("STMicroelectronics STM32F072CBT6")?;
        st.sheets = vec![crate::Sheet {
            title: "stm32f072.pdf".into(),
            pages: 128,
        }];
        st.pages = crate::Pages {
            document: "stm32f072.pdf".into(),
            pin_table: 34,
            drawing: 115,
            ordering: 50,
            ..Default::default()
        };
        st.open.clear();
        let entry = crate::open(&mut st, "read", 0);
        let unrelated_p50 = page_text(
            50,
            "6.3 Electrical characteristics\n\
             All voltages are referenced to VSS unless otherwise specified.\n\
             Typical values are measured at TA = 25 C and VDD = 3.3 V.\n",
        );
        let view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            unrelated_p50.as_str(),
        )]));
        let (st_after, reqs) = crate::step(
            Some(st),
            sparksmith_generator_sdk::step::wire::Event::Reply {
                id: entry.id,
                handle: "blob:read".into(),
                view,
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert_ne!(
            st_after.phase,
            Phase::Package,
            "absent/non-scheme ordering page must NOT silently proceed into Package phase"
        );
        let early_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Decide {
                    id,
                    decision,
                    recommended,
                } if decision.id == "pages/ordering-admissibility" && recommended.is_empty() => {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| format!("expected immediate early admissibility card: {reqs:?}"))?;

        // Revising ordering page to p. 124 (real ordering scheme) re-reads and proceeds cleanly!
        let (st_rev, rev_reqs) = crate::step(
            Some(st_after),
            sparksmith_generator_sdk::step::wire::Event::Answer {
                id: early_id,
                action: "choose".into(),
                values: r#"{"fields":{"ordering":"124"}}"#.into(),
                actor: "agent".into(),
            },
        )?;
        assert_eq!(st_rev.pages.ordering, 124);
        let read2_id = rev_reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text" && params.contains("124") => Some(*id),
                _ => None,
            })
            .ok_or_else(|| {
                format!("expected re-read with revised ordering page 124: {rev_reqs:?}")
            })?;

        let scheme_p124 = page_text(
            124,
            "7 Ordering information scheme\n\
             STM32 = ARM-based 32-bit microcontroller\n\
             C = 48/49 pins\n\
             T = LQFP\n\
             6 = Industrial temperature range, -40 to 85 C\n",
        );
        let view124 = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            scheme_p124.as_str(),
        )]));
        let (st_ok, ok_reqs) = crate::step(
            Some(st_rev),
            sparksmith_generator_sdk::step::wire::Event::Reply {
                id: read2_id,
                handle: "blob:read2".into(),
                view: view124,
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert_eq!(
            st_ok.phase,
            Phase::Package,
            "valid ordering-scheme page must proceed to Package"
        );
        assert!(
            ok_reqs
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "package"))
        );
        Ok(())
    }

    #[test]
    fn f12_forbids_partial_digit_auto_settle_and_fixes_2962_2762_2574() -> Result<(), String> {
        // 1. 2962: Taiwan Semiconductor BZV55B5V1 L0G — when only `L0G` matches,
        //    `settle_number` MUST NOT auto-settle as `L0G` because `BZV55B5V1` is left behind!
        let p_2962 = page_text(
            1,
            "ORDERING INFORMATION\n\
             ORDERING CODE(1)(2) PACKAGE PACKING\n\
             L0G MiniMELF 2,500 / 7\" Tape & Reel\n",
        );
        // Header `ORDERING CODE(1)(2)` must parse as `ColKind::Identity`.
        let parsed_2962 = pages_of(&p_2962);
        let row_schema = parsed_2962[0]
            .lines
            .iter()
            .find_map(|l| l.schema.as_ref())
            .ok_or("expected OrderingSchema from ORDERING CODE(1)(2)")?;
        assert_eq!(row_schema.cols[row_schema.identity_col], ColKind::Identity);
        assert_eq!(header_word("code(1)(2)"), "code");
        assert_eq!(header_word("code(1,2"), "code");

        let mut st_2962 = crate::tests::started("Taiwan Semiconductor BZV55B5V1 L0G")?;
        st_2962.pages.document = "bzv55.pdf".into();
        st_2962.pages.ordering = 1;
        let dec_2962 = number_decision(&st_2962, &p_2962, 1);
        let reqs_2962 = settle_number(&mut st_2962, dec_2962);
        assert!(
            st_2962.mpn.is_empty(),
            "2962 must NEVER auto-settle partial token L0G: mpn={}",
            st_2962.mpn
        );
        let Some(Request::Decide { recommended, .. }) = reqs_2962.first() else {
            return Err(format!(
                "expected review Decide for 2962, got {reqs_2962:?}"
            ));
        };
        assert!(
            recommended.is_empty(),
            "2962 partial match must emit empty recommended, got {recommended:?}"
        );

        // If `ordering_scheme_page > 0`, partial match escalates to scheme_number_decision.
        let mut st_2962_scheme = crate::tests::started("Taiwan Semiconductor BZV55B5V1 L0G")?;
        st_2962_scheme.pages.document = "bzv55.pdf".into();
        st_2962_scheme.pages.ordering = 1;
        st_2962_scheme.ordering_scheme_page = 1;
        let dec_2962s = number_decision(&st_2962_scheme, &p_2962, 1);
        let reqs_2962s = settle_number(&mut st_2962_scheme, dec_2962s);
        assert!(st_2962_scheme.mpn.is_empty());
        let Some(Request::Decide {
            decision,
            recommended,
            ..
        }) = reqs_2962s.first()
        else {
            return Err(format!(
                "expected scheme Decide for 2962, got {reqs_2962s:?}"
            ));
        };
        assert!(recommended.is_empty());
        assert_eq!(decision.candidates[0].value, "BZV55B5V1 L0G");
        assert!(
            decision.candidates[0]
                .evidence
                .iter()
                .any(|e| e.location == ORDERING_SCHEME_LOCATION)
        );

        // 2. 2762: Central Semiconductor Corp. 2N3905 — `MARKING: FULL PART NUMBER` is NOT
        //    a table header and `MAXIMUM RATINGS` terminates any active ordering table.
        let p_2762 = page_text(
            1,
            "2N3905\n2N3906\n\
             PNP SILICON TRANSISTOR\n\
             MARKING: FULL PART NUMBER\n\
             MAXIMUM RATINGS: (TA=25°C)\n\
             2N3906 2N3905 40 V\n",
        );
        let parsed_2762 = pages_of(&p_2762);
        assert!(
            parsed_2762[0].lines.iter().all(|l| l.schema.is_none()),
            "MARKING: FULL PART NUMBER must NOT open an OrderingSchema"
        );
        let mut st_2762 = crate::tests::started("Central Semiconductor Corp. 2N3905")?;
        st_2762.pages.document = "2n3905.pdf".into();
        st_2762.pages.ordering = 1;
        let dec_2762 = number_decision(&st_2762, &p_2762, 1);
        assert!(
            dec_2762.candidates.iter().any(|c| c.value == "2N3905"),
            "2N3905 must be offered: {:?}",
            dec_2762.candidates
        );
        assert!(
            !dec_2762.candidates.iter().any(|c| c.value == "2N3906"),
            "2N3906 must NOT replace 2N3905: {:?}",
            dec_2762.candidates
        );

        // Defense-in-depth: even if a real ordering table puts 2N3905 in Marking alongside
        // 2N3906 on a page that also has a standalone title/heading `2N3905`, preserve `2N3905`
        // as a review candidate alongside `2N3906` (and never auto-settle).
        let p_2762_table = page_text(
            1,
            "2N3905\n\
             Part Number Marking Package\n\
             2N3906 2N3905 TO-92\n\
             MAXIMUM RATINGS\n\
             VCEO 40 V\n",
        );
        let parsed_2762_t = pages_of(&p_2762_table);
        let vceo_line = parsed_2762_t[0]
            .lines
            .iter()
            .find(|l| l.words.first().map(String::as_str) == Some("vceo"))
            .ok_or("missing VCEO line")?;
        assert!(
            vceo_line.schema.is_none(),
            "MAXIMUM RATINGS must terminate active ordering schema"
        );
        let dec_2762_t = number_decision(&st_2762, &p_2762_table, 1);
        assert!(single_verified(&dec_2762_t).is_none());
        let vals_2762: Vec<&str> = dec_2762_t
            .candidates
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert!(
            vals_2762.contains(&"2N3906") && vals_2762.contains(&"2N3905"),
            "standalone heading 2N3905 must be preserved alongside marking resolution: {vals_2762:?}"
        );

        // 3. 2574: Vishay Semiconductors BAT41-TR — `PART  ORDERING CODE  CIRCUIT CONFIGURATION
        //    TYPE MARKING  REMARKS` with `BAT41  BAT41-TR or BAT41-TAP  Single  BAT41  Tape and reel`.
        let p_2574 = page_text(
            1,
            "ORDERING INFORMATION\n\
             PART  ORDERING CODE  CIRCUIT CONFIGURATION  TYPE MARKING  REMARKS\n\
             BAT41  BAT41-TR or BAT41-TAP  Single  BAT41  Tape and reel\n",
        );
        let parsed_2574 = pages_of(&p_2574);
        let sch_2574 = parsed_2574[0]
            .lines
            .iter()
            .find_map(|l| l.schema.as_ref())
            .ok_or("expected OrderingSchema for Vishay BAT41")?;
        assert_eq!(
            sch_2574.identity_col, 1,
            "identity_col must stay at 1: {sch_2574:?}"
        );
        assert_eq!(
            sch_2574.cols,
            vec![
                ColKind::Other,
                ColKind::Identity,
                ColKind::Other,
                ColKind::Marking,
                ColKind::Other
            ]
        );
        for (part, expected) in [
            ("Vishay Semiconductors BAT41-TR", "BAT41-TR"),
            ("Vishay Semiconductors BAT41-TAP", "BAT41-TAP"),
        ] {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "bat41.pdf".into();
            st.pages.ordering = 1;
            let dec = number_decision(&st, &p_2574, 1);
            assert!(
                single_verified(&dec).is_some(),
                "{part} must auto-verify as ColKind::Identity: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st, dec);
            assert_eq!(st.mpn, expected);
        }

        // Prefix-refusal guard in `classify_in_ordering_row`: if a misparsed table puts
        // `BAT41` in Identity and `BAT41-TR` in Marking, refuse the bogus `BAT41` resolution!
        let p_bogus_2574 = page_text(
            1,
            "Part Number Marking Package\n\
             BAT41 BAT41-TR DO-35\n",
        );
        let mut st_bogus = crate::tests::started("Vishay Semiconductors BAT41-TR")?;
        st_bogus.pages.document = "bat41.pdf".into();
        st_bogus.pages.ordering = 1;
        let dec_bogus = number_decision(&st_bogus, &p_bogus_2574, 1);
        assert!(
            !dec_bogus.candidates.iter().any(|c| c.value == "BAT41"),
            "BAT41-TR must NEVER resolve to shorter prefix BAT41: {:?}",
            dec_bogus.candidates
        );
        Ok(())
    }

    #[test]
    fn f5_never_aborts_unasked_and_handles_spaces_footnotes_and_slash_shorthand()
    -> Result<(), String> {
        // 1. Unprinted MPN opens interactive `part/number` decision with `recommended == ""`
        //    instead of terminating with 0 Parts unasked, and supports custom MPN or `stop`.
        let p_unprinted = page_text(
            1,
            "Ordering Information\n\
             Order code Package Packing\n\
             REAL1234A SOIC-8 Tape and reel\n",
        );
        let mut st = crate::tests::started("Vendor MISSING999")?;
        st.pages.document = "v.pdf".into();
        st.pages.ordering = 0;
        let view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            p_unprinted.as_str(),
        )]));
        let reqs = replied(&mut st, "pub-read", "blob:p1".into(), &view, None, false);
        assert_eq!(st.phase, Phase::PartNumber);
        let Some(Request::Decide {
            decision,
            recommended,
            ..
        }) = reqs.first()
        else {
            return Err(format!(
                "expected interactive part/number Decide, got {reqs:?}"
            ));
        };
        assert_eq!(decision.id, "part/number");
        assert!(
            recommended.is_empty(),
            "unprinted number decision must emit empty recommended"
        );

        // Submitting a verified printed order code succeeds via `verify_custom_mpn`.
        let mut st_custom = st.clone();
        let reqs_c = answered_by(
            &mut st_custom,
            "pub-number",
            r#"{"value":"REAL1234A"}"#,
            "agent",
        );
        assert!(reqs_c.iter().any(|r| matches!(r, Request::Data { .. })));
        let _ = replied(
            &mut st_custom,
            "pub-verify-mpn",
            "blob:p1".into(),
            &view,
            None,
            false,
        );
        assert_eq!(st_custom.mpn, "REAL1234A");

        // Explicitly choosing `stop` ends cleanly unpublished.
        let reqs_stop = answered_by(&mut st, "pub-number", r#"{"value":"stop"}"#, "person");
        assert!(reqs_stop.iter().any(|r| matches!(
            r,
            Request::Done {
                outcome: Outcome::Partial,
                ..
            }
        )));

        // 2. 0697: `Order code LIS2DW12 TR` matches `LIS2DW12TR` while numeric boundary guards hold.
        let p_0697 = page_text(
            1,
            "Ordering information\n\
             Order code LIS2DW12 TR\n\
             Part Number: 0 273 141 185\n",
        );
        let mut st_0697 = crate::tests::started("STMicroelectronics LIS2DW12TR")?;
        st_0697.pages.document = "lis2dw12.pdf".into();
        st_0697.pages.ordering = 1;
        let dec_0697 = number_decision(&st_0697, &p_0697, 1);
        assert!(
            single_verified(&dec_0697).is_some(),
            "LIS2DW12 TR must match LIS2DW12TR: {:?}",
            dec_0697.candidates
        );
        // Negative control: `273` inside `0 273 141 185` must still NOT match!
        let mut st_273 = crate::tests::started("Bosch 273")?;
        st_273.pages.document = "lis2dw12.pdf".into();
        st_273.pages.ordering = 1;
        assert!(
            number_decision(&st_273, &p_0697, 1).candidates.is_empty(),
            "partial numeric 273 inside 0 273 141 185 must still be rejected"
        );

        // 3. Trailing footnote marks (`*`, `**`, `†`, `¹`) match verbatim and store clean MPNs.
        let p_fn = page_text(
            1,
            "ORDERING INFORMATION\n\
             Part Number Package Packing\n\
             ICL7660CBAZA* SOIC-8 Tube\n\
             SZNUP2105LT1G* SOT-23 Tape\n\
             LM2575-5.0WU** TO-263 Tube\n\
             DEV100A† SOIC-8 Tube\n\
             DEV200B¹ SOIC-8 Tube\n",
        );
        for (part, expected) in [
            ("Renesas ICL7660CBAZA", "ICL7660CBAZA"),
            ("onsemi SZNUP2105LT1G", "SZNUP2105LT1G"),
            ("Microchip LM2575-5.0WU", "LM2575-5.0WU"),
            ("Vendor DEV100A", "DEV100A"),
            ("Vendor DEV200B", "DEV200B"),
        ] {
            let mut st_fn = crate::tests::started(part)?;
            st_fn.pages.document = "fn.pdf".into();
            st_fn.pages.ordering = 1;
            let dec = number_decision(&st_fn, &p_fn, 1);
            assert!(
                single_verified(&dec).is_some(),
                "{part}: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st_fn, dec);
            assert_eq!(st_fn.mpn, expected);
        }

        // 4. Suffix-slash shorthand expansion (`LM311D/DT`, `MMBZ5242BLT1G/T3G`, `ESD5Z3.3T1G/T5G`).
        let p_slash = page_text(
            1,
            "Ordering Information\n\
             Order code Package Packing\n\
             LM311D/DT SO-8 Tube\n\
             MMBZ5242BLT1G/T3G SOT-23 Reel\n\
             ESD5Z3.3T1G/T5G SOD-523 Reel\n",
        );
        for (part, expected) in [
            ("STMicroelectronics LM311D", "LM311D"),
            ("STMicroelectronics LM311DT", "LM311DT"),
            ("onsemi MMBZ5242BLT1G", "MMBZ5242BLT1G"),
            ("onsemi MMBZ5242BLT3G", "MMBZ5242BLT3G"),
            ("onsemi ESD5Z3.3T1G", "ESD5Z3.3T1G"),
            ("onsemi ESD5Z3.3T5G", "ESD5Z3.3T5G"),
        ] {
            let mut st_sl = crate::tests::started(part)?;
            st_sl.pages.document = "sl.pdf".into();
            st_sl.pages.ordering = 1;
            let dec = number_decision(&st_sl, &p_slash, 1);
            assert!(
                single_verified(&dec).is_some(),
                "{part}: {:?}",
                dec.candidates
            );
            let _ = settle_number(&mut st_sl, dec);
            assert_eq!(st_sl.mpn, expected);
        }
        // Negative control: unrelated suffix does not match slash shorthand.
        let mut st_sl_bad = crate::tests::started("STMicroelectronics LM311X")?;
        st_sl_bad.pages.document = "sl.pdf".into();
        st_sl_bad.pages.ordering = 1;
        assert!(
            number_decision(&st_sl_bad, &p_slash, 1)
                .candidates
                .is_empty()
        );
        assert!(expand_slash_shorthand("3000/Tape").is_empty());
        Ok(())
    }

    #[test]
    fn f1_f2_headings_templates_headingless_decode_sparse_cid_and_numeric_rows()
    -> Result<(), String> {
        // 1. F1 extended headings & templates (`PZ254V-11-XX`, `ABS07 - 32. 768 kHz -`, `Q13FC1350xxxx00`).
        let p_pz = page_text(
            1,
            "Ordering Grid\n\
             PZ254V-11-XX\n\
             2.Pin位数: 02-40P\n",
        );
        let tok_pz = pages_of(&p_pz);
        assert!(page_has_ordering_scheme(
            &tok_pz[0],
            &p_pz,
            "XKB PZ254V-11-04P"
        ));

        let p_abs = page_text(
            2,
            "Part Identification\n\
             ABS07 - 32. 768 kHz - □ - □\n\
             a. Model\n\
             b. Frequency\n",
        );
        let tok_abs = pages_of(&p_abs);
        assert!(page_has_ordering_scheme(
            &tok_abs[0],
            &p_abs,
            "Abracon ABS07-32.768KHZ-T"
        ));

        // Headingless decode legend (NorComp / Samtec): code_rows >= 3 + template or >= 2 decode keywords.
        let p_norcomp = page_text(
            1,
            "182-YYY-113R531\n\
             182 = SERIES\n\
             009 = 9 POSITIONS\n\
             113 = GOLD PLATING TERMINATION\n",
        );
        let tok_nc = pages_of(&p_norcomp);
        assert!(page_has_ordering_scheme(
            &tok_nc[0],
            &p_norcomp,
            "NorComp 182-009-113R531"
        ));

        // Negative controls: complete-code tables (2412 LM393, 1479 BSS138) remain strictly FALSE!
        let p_2412 = page_text(
            7,
            "ORDERING INFORMATION\n\
             Device Operating Temperature Range Package Shipping\n\
             LM393DG 0 C to +70 C SOIC-8 98 Units / Rail\n\
             LM393NG 0 C to +70 C PDIP-8 50 Units / Rail\n",
        );
        let tok_2412 = pages_of(&p_2412);
        assert!(!page_has_ordering_scheme(
            &tok_2412[0],
            &p_2412,
            "onsemi LM393N7"
        ));

        let p_1479 = page_text(
            1,
            "Ordering Information\n\
             Part Number Package Packing Qty. Carrier\n\
             BSS138-7-F SOT23 3000 Tape & Reel\n",
        );
        let tok_1479 = pages_of(&p_1479);
        assert!(!page_has_ordering_scheme(
            &tok_1479[0],
            &p_1479,
            "Diodes Incorporated BSS138-7-7"
        ));

        // 2. Sparse CID / header-only ordering page passes early admissibility & routes to visual review.
        let cid_doc = format!(
            "{}{}",
            page_text(
                1,
                "Vendor Electronics\nPrecision Power Switch Series Datasheet\nHigh efficiency integrated device.\n"
            ),
            page_text(
                2,
                "www.vendor-semi.com\nCopyright © 2026 Vendor Corp. All rights reserved.\nPage 2 of 4\nRev 1.2\nCAD\n"
            )
        );
        assert!(page_is_header_only_sparse(
            &page_raw_text(&cid_doc, 2).ok_or("missing page 2")?
        ));
        let mut st_cid = crate::tests::started("Vendor CID1234A")?;
        st_cid.sheets = vec![crate::Sheet {
            title: "cid.pdf".into(),
            pages: 2,
        }];
        st_cid.pages.document = "cid.pdf".into();
        st_cid.pages.ordering = 2;
        assert_eq!(
            check_early_ordering_admissibility(&st_cid, &cid_doc),
            EarlyOrderingCheck::Admissible
        );
        let cid_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            cid_doc.as_str(),
        )]));
        let _ = replied(
            &mut st_cid,
            "pub-read",
            "blob:cid".into(),
            &cid_view,
            None,
            false,
        );
        assert!(st_cid.number_page_blind);
        // Simulate whole-doc search reading page 1 (searchable) then page 2 (sparse): must still
        // end at visual_number_decision with `recommended == ""`!
        let p1_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            page_text(1, "Vendor Electronics\nPrecision Power Switch Series Datasheet\nHigh efficiency integrated device.\n").as_str(),
        )]));
        let _ = replied(
            &mut st_cid,
            "pub-more",
            "blob:p1".into(),
            &p1_view,
            None,
            false,
        );
        let p2_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            page_text(
                2,
                "www.vendor-semi.com\nCopyright © 2026\nPage 2 of 4\nCAD\n",
            )
            .as_str(),
        )]));
        let vis_reqs = replied(
            &mut st_cid,
            "pub-more",
            "blob:p2".into(),
            &p2_view,
            None,
            false,
        );
        let Some(Request::Decide {
            decision,
            recommended,
            ..
        }) = vis_reqs.first()
        else {
            return Err(format!(
                "expected visual Decide for CID ordering page, got {vis_reqs:?}"
            ));
        };
        assert!(recommended.is_empty());
        assert!(
            decision.candidates[0]
                .evidence
                .iter()
                .any(|e| e.location.contains("visual review"))
        );

        // 3. F2 numeric-only scheme rows (`F = 20`, `C = 48`, `.120 [3.05]`) without multi-row bleed.
        assert!(is_code_meaning_line("F = 20"));
        assert!(is_code_meaning_line("C = 48"));
        assert!(is_code_meaning_line("01 = .120 [3.05]"));
        assert!(!is_code_meaning_line("12:30"));
        assert!(segment_quote_is_scheme_row("F", "F = 20", false));
        assert!(segment_quote_is_scheme_row("C", "C = 48", false));
        assert!(segment_quote_is_scheme_row("01", "01 = .120 [3.05]", false));
        assert!(!segment_quote_is_scheme_row("F", "F = 20\nK = 32", false));
        assert!(!segment_quote_is_scheme_row("F", "F = 20 / K = 32", false));
        assert!(!segment_quote_is_scheme_row("7", "7", false));
        assert!(!rhs_has_sibling_code_assignment("48/49 pins"));
        assert!(rhs_has_sibling_code_assignment("20\nK = 32"));
        assert!(rhs_has_sibling_code_assignment("20 / K = 32"));
        Ok(())
    }

    #[test]
    fn f7_composed_templates_ranges_parenthesized_spaced_and_cross_page() -> Result<(), String> {
        // 1. 0626 EL817S1(TU): parenthesized option segment + option-table row.
        assert!(is_literal_separator("("));
        assert!(is_literal_separator(")"));
        assert!(is_literal_separator("."));
        assert!(segment_token_in_quote(
            "(TU)",
            "S1 (TU) Surface mount, tape and reel"
        ));
        assert!(segment_quote_is_scheme_row(
            "(TU)",
            "S1 (TU) Surface mount, tape and reel",
            false
        ));
        assert!(segment_quote_is_scheme_row(
            "S1",
            "S1 (TU) Surface mount, tape and reel",
            false
        ));

        // 2. 1159 multi-line Unicode quotes `Internal code\n“A” or blank`.
        assert!(segment_quote_is_scheme_row(
            "A",
            "Internal code\n\u{201C}A\u{201D} or blank",
            false
        ));

        // 3. 1287 `'/'`-joined `64 pins/68 pins` -> `[64, 68]`.
        let (_, pins_1287) = extract_quote_package_and_pins("R = 64 pins/68 pins");
        assert_eq!(pins_1287, vec![64, 68]);

        // 4. 0823/1339 `\u{FFFD}` between digits normalized ONLY on `page_raw`.
        assert!(quote_verbatim_on_page(
            "33 = 3\u{FFFD}3V output",
            "33 = 3.3V output"
        ));
        assert!(!quote_verbatim_on_page(
            "33 = 3.3V output",
            "33 = 3\u{FFFD}3V output"
        ));

        // 5. Suffix columns, range membership, spaced fixed template literals.
        assert!(segment_quote_is_scheme_row(
            "-7",
            "3,000/Tape & Reel -7",
            false
        ));
        assert!(segment_token_in_quote("04P", "2.Pin位数: 02-40P"));
        assert!(segment_quote_is_scheme_row(
            "04P",
            "2.Pin位数: 02-40P",
            false
        ));
        assert!(segment_token_in_quote("-07", "Positions -02 THRU -50"));
        assert!(!segment_token_in_quote("-99", "Positions -02 THRU -50"));
        assert!(segment_token_in_quote("32.768KHZ", "ABS07 - 32. 768 kHz -"));
        assert!(segment_quote_is_scheme_row(
            "32.768KHZ",
            "ABS07 - 32. 768 kHz -",
            false
        ));

        // 6. 0876 spaced example code on ordering-scheme page matches directly!
        let p_0876 = page_text(
            4,
            "Ordering information\n\
             Example: 3 6 . 1 1 . 9 . 0 1 2 . 4 0 1 1\n\
             36 = Series\n\
             11 = 1 CO\n",
        );
        let mut st_0876 = crate::tests::started("Finder 36.11.9.012.4011")?;
        st_0876.pages.document = "finder36.pdf".into();
        st_0876.pages.ordering = 4;
        let dec_0876 = number_decision(&st_0876, &p_0876, 4);
        assert!(
            single_verified(&dec_0876).is_some(),
            "0876 spaced example code must verify: {:?}",
            dec_0876.candidates
        );
        let _ = settle_number(&mut st_0876, dec_0876);
        assert_eq!(st_0876.mpn, "36.11.9.012.4011");

        // 7. Cross-page base-device row (`B240A` on Electrical Characteristics p. 2) +
        //    placeholder template (`B2xxA-13-F` on Ordering Information p. 5) passes!
        let doc_b240 = format!(
            "{}{}",
            page_text(
                2,
                "Electrical Characteristics\n\
                 Part Number VRRM IF VF\n\
                 B240A 40 2.0 0.50\n"
            ),
            page_text(
                5,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 B2xxA-13-F 3,000/Tape & Reel\n"
            )
        );
        let mut st_b240 = crate::tests::started("Diodes Incorporated B240A-13-F")?;
        st_b240.pages.document = "b220.pdf".into();
        st_b240.pages.ordering = 5;
        st_b240.ordering_scheme_page = 5;
        st_b240.asking = Some(scheme_number_decision(&st_b240, 5));
        let ans_b240 = r#"{
            "value": "B240A-13-F",
            "segments": [
                {"text": "B240A", "quote": "B240A 40 2.0 0.50", "page": 2},
                {"text": "-13-F", "quote": "B2xxA-13-F 3,000/Tape & Reel", "page": 5}
            ]
        }"#;
        let _ = answered_by(&mut st_b240, "pub-number", ans_b240, "agent");
        let b240_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            doc_b240.as_str(),
        )]));
        let _ = replied(
            &mut st_b240,
            "pub-verify-scheme",
            "blob:b240".into(),
            &b240_view,
            None,
            false,
        );
        assert_eq!(st_b240.mpn, "B240A-13-F");

        // Negative control: unsupported code `B299A-13-F` not on p. 2 must still be refused!
        let mut st_b299 = crate::tests::started("Diodes Incorporated B299A-13-F")?;
        st_b299.pages.document = "b220.pdf".into();
        st_b299.pages.ordering = 5;
        st_b299.ordering_scheme_page = 5;
        st_b299.asking = Some(scheme_number_decision(&st_b299, 5));
        let ans_b299 = r#"{
            "value": "B299A-13-F",
            "segments": [
                {"text": "B299A", "quote": "B299A 99 2.0 0.50", "page": 2},
                {"text": "-13-F", "quote": "B2xxA-13-F 3,000/Tape & Reel", "page": 5}
            ]
        }"#;
        let _ = answered_by(&mut st_b299, "pub-number", ans_b299, "agent");
        let _ = replied(
            &mut st_b299,
            "pub-verify-scheme",
            "blob:b240".into(),
            &b240_view,
            None,
            false,
        );
        assert!(st_b299.mpn.is_empty(), "unprinted B299A must be refused");
        Ok(())
    }

    #[test]
    fn f11_ep_and_tab_lead_count_compatibility_and_ufqfpn_family() -> Result<(), String> {
        assert_eq!(package_family("UFQFPN20"), Some("qfn"));
        assert_eq!(package_family("VFQFPN-32"), Some("qfn"));
        assert_eq!(package_family("QFPN-24"), Some("qfn"));

        // 1. UFQFPN-20 with 21 terminals (20 leads + 1 exposed pad) matches `F = 20` scheme row!
        let p_ufq = page_text(
            50,
            "Ordering information scheme\n\
             STM32 = ARM MCU\n\
             F = 20\n\
             U = UFQFPN\n",
        );
        let mut st_ufq = crate::tests::started("STMicroelectronics STM32FU")?;
        st_ufq.pages.document = "ufq.pdf".into();
        st_ufq.pages.ordering = 50;
        st_ufq.ordering_scheme_page = 50;
        st_ufq.code = "UFQFPN20".into();
        st_ufq.terminals = 21;
        st_ufq.ep_terminals = 1;
        assert!(pin_count_compatible(&st_ufq, 20));
        assert!(pin_count_compatible(&st_ufq, 21));
        assert!(!pin_count_compatible(&st_ufq, 32));
        assert_eq!(
            package_conflict_detail(
                &st_ufq,
                drafted_package_family(&st_ufq),
                Some("qfn"),
                Some(20)
            ),
            None
        );
        assert!(
            package_conflict_detail(
                &st_ufq,
                drafted_package_family(&st_ufq),
                Some("qfn"),
                Some(32)
            )
            .is_some()
        );
        let _ = p_ufq;

        // 2. Non-zero `ep_width` in `read_params` grants 1 EP terminal on gull-wing package.
        let mut st_ep = crate::tests::started("TI TPS5430DDAR")?;
        st_ep.code = "SOIC-8".into();
        st_ep.terminals = 9;
        st_ep
            .read_params
            .insert("ep_width".into(), crate::lengths::Param::Whole(2_400_000));
        assert_eq!(ep_terminal_count(&st_ep), 1);
        assert!(pin_count_compatible(&st_ep, 8));
        assert!(!pin_count_compatible(&st_ep, 16));

        // 3. SOT-223 / TO-252 tab fallback (4 terminals = 3 leads + 1 tab).
        let mut st_tab = crate::tests::started("AMS AMS1117-3.3")?;
        st_tab.code = "SOT-223".into();
        st_tab.terminals = 4;
        assert_eq!(ep_terminal_count(&st_tab), 1);
        assert!(pin_count_compatible(&st_tab, 3));
        assert!(!pin_count_compatible(&st_tab, 5));

        // 4. Non-EP LQFP-48 must NOT falsely gain an EP terminal!
        let mut st_lqfp = crate::tests::started("ST STM32F072CBT6")?;
        st_lqfp.code = "LQFP48".into();
        st_lqfp.terminals = 48;
        assert_eq!(ep_terminal_count(&st_lqfp), 0);
        assert!(pin_count_compatible(&st_lqfp, 48));
        assert!(!pin_count_compatible(&st_lqfp, 47));
        assert!(!pin_count_compatible(&st_lqfp, 64));
        Ok(())
    }

    #[test]
    fn f14_separate_ordering_document_routes_publish_and_falls_back_for_maker() -> Result<(), String>
    {
        let mut st = crate::tests::started("Acme AC9001TR")?;
        st.sheets = vec![
            crate::Sheet {
                title: "main.pdf".into(),
                pages: 10,
            },
            crate::Sheet {
                title: "ordering.pdf".into(),
                pages: 2,
            },
        ];
        st.pages = crate::Pages {
            document: "main.pdf".into(),
            pin_table: 3,
            drawing: 8,
            ordering: 2,
            ordering_document: "ordering.pdf".into(),
            ..Default::default()
        };
        assert_eq!(last_page(&st), 2);
        let pub_reqs = start(&mut st);
        let Some(Request::Call { params, .. }) = pub_reqs.first() else {
            return Err(format!("expected pub-read call, got {pub_reqs:?}"));
        };
        assert!(
            params.contains("ordering.pdf"),
            "pub-read must target ordering_document: {params}"
        );

        // Ordering doc prints order code `AC9001TR` without maker name `Acme`.
        let ord_text = format!(
            "{}{}",
            page_text(1, "Ordering Addendum\nCover\n"),
            page_text(2, "Order code Package\nAC9001TR SOT-23\n")
        );
        let ord_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            ord_text.as_str(),
        )]));
        let _ = replied(
            &mut st,
            "pub-read",
            "blob:ord".into(),
            &ord_view,
            None,
            false,
        );
        assert_eq!(st.mpn, "AC9001TR");

        // `pub-reread` finds no document-printed maker on `ordering.pdf` -> falls back to
        // `pub-maker-doc` reading page 1 of `main.pdf`!
        let reread_reqs = replied(
            &mut st,
            "pub-reread",
            "blob:ord".into(),
            &ord_view,
            None,
            false,
        );
        let Some(Request::Call { entry, params, .. }) = reread_reqs.first() else {
            return Err(format!(
                "expected pub-maker-doc fallback call, got {reread_reqs:?}"
            ));
        };
        assert_eq!(entry, "assist.document_text");
        assert!(
            params.contains("main.pdf"),
            "pub-maker-doc must fall back to pages.document: {params}"
        );

        let main_p1 = page_text(1, "Acme Semiconductor\nAC9001 Series Datasheet\n");
        let main_view = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            main_p1.as_str(),
        )]));
        let _ = replied(
            &mut st,
            "pub-maker-doc",
            "blob:main1".into(),
            &main_view,
            None,
            false,
        );
        assert_eq!(st.manufacturer, "Acme");
        Ok(())
    }

    #[test]
    fn rc2b_must_fix_1_rejects_fake_composed_codes_and_accepts_device_expansions()
    -> Result<(), String> {
        let submit_scheme = |part: &str,
                             doc: &str,
                             ord_page: u32,
                             terminals: u32,
                             payload: &str|
         -> Result<String, String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ord_page;
            st.ordering_scheme_page = ord_page;
            st.terminals = terminals;
            st.asking = Some(scheme_number_decision(&st, ord_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc)]));
            let _ = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:ds".into(),
                &view,
                None,
                false,
            );
            Ok(st.mpn)
        };

        // Unit checks on device-token expansion, slash shorthand, template parens, spaced chunks, and marking boilerplate.
        assert_eq!(
            expand_device_token("SMBJ22(C)A"),
            vec![
                "smbj22ca".to_string(),
                "smbj22a".to_string(),
                "smbj22".to_string()
            ]
        );
        assert_eq!(
            expand_device_token("B240/A"),
            vec!["b240".to_string(), "b240a".to_string()]
        );
        assert_eq!(
            expand_slash_shorthand("B240/A"),
            vec!["b240".to_string(), "b240a".to_string()]
        );
        assert!(!has_spaced_template_chunk("3000", "3000"));
        assert!(!is_code_meaning_line("K38 = Product Type Marking Code"));
        assert!(!is_code_meaning_line("YM = Date Code Marking"));
        assert!(!is_code_meaning_line("Y = Year (ex: U = 2007)"));
        assert!(!is_code_meaning_line("M = Month (ex: 9 = September)"));
        assert!(segment_matches_template_in_quote(
            "a-13-f",
            "SMBJXXX(C)A-13-F 3,000/Tape & Reel"
        ));
        assert!(segment_matches_template_in_quote(
            "ca-13-f",
            "SMBJXXX(C)A-13-F 3,000/Tape & Reel"
        ));

        // 1. B2xxA family (2788): accept B240A-13-F from B240/A; reject B228A-13-F, B235-13-F, B528C-13-F.
        let doc_b2xx = format!(
            "{}{}",
            page_text(
                2,
                "Maximum Ratings\n\
                 Characteristic Symbol B220/A B230/A B240/A Unit\n\
                 VR(RMS) 14 21 28 35 42 V\n"
            ),
            page_text(
                5,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 B2xxA-13-F 3,000/Tape & Reel\n\
                 B2xx-13-F 3,000/Tape & Reel\n\
                 B5xxC-13-F 3,000/Tape & Reel\n"
            )
        );
        let ok_b240 = submit_scheme(
            "Diodes Incorporated B240A-13-F",
            &doc_b2xx,
            5,
            2,
            r#"{
                "value": "B240A-13-F",
                "segments": [
                    {"text": "B240A", "quote": "Characteristic Symbol B220/A B230/A B240/A Unit", "page": 2},
                    {"text": "-13-F", "quote": "B2xxA-13-F 3,000/Tape & Reel", "page": 5}
                ]
            }"#,
        )?;
        assert_eq!(ok_b240, "B240A-13-F");
        // Also accept placeholder-fill decomposition `B2` + `40` + `A-13-F` from standalone `B240/A`.
        let ok_b240_fill = submit_scheme(
            "Diodes Incorporated B240A-13-F",
            &doc_b2xx,
            5,
            2,
            r#"{
                "value": "B240A-13-F",
                "segments": [
                    {"text": "B2", "quote": "B2xxA-13-F 3,000/Tape & Reel", "page": 5},
                    {"text": "40", "quote": "B240/A", "page": 2},
                    {"text": "A-13-F", "quote": "B2xxA-13-F 3,000/Tape & Reel", "page": 5}
                ]
            }"#,
        )?;
        assert_eq!(ok_b240_fill, "B240A-13-F");

        for (fake_part, fake_payload) in [
            (
                "Diodes Incorporated B228A-13-F",
                r#"{"value":"B228A-13-F","segments":[
                    {"text":"B2","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5},
                    {"text":"28","quote":"VR(RMS) 14 21 28 35 42 V","page":2},
                    {"text":"A-13-F","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5}
                ]}"#,
            ),
            (
                "Diodes Incorporated B228A-13-F",
                r#"{"value":"B228A-13-F","segments":[
                    {"text":"B2","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5},
                    {"text":"28","quote":"28 35 42 V","page":2},
                    {"text":"A-13-F","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5}
                ]}"#,
            ),
            (
                "Diodes Incorporated B235-13-F",
                r#"{"value":"B235-13-F","segments":[
                    {"text":"B2","quote":"B2xx-13-F 3,000/Tape & Reel","page":5},
                    {"text":"35","quote":"VR(RMS) 14 21 28 35 42 V","page":2},
                    {"text":"-13-F","quote":"B2xx-13-F 3,000/Tape & Reel","page":5}
                ]}"#,
            ),
            (
                "Diodes Incorporated B528C-13-F",
                r#"{"value":"B528C-13-F","segments":[
                    {"text":"B5","quote":"B5xxC-13-F 3,000/Tape & Reel","page":5},
                    {"text":"28","quote":"VR(RMS) 14 21 28 35 42 V","page":2},
                    {"text":"C-13-F","quote":"B5xxC-13-F 3,000/Tape & Reel","page":5}
                ]}"#,
            ),
        ] {
            let got = submit_scheme(fake_part, &doc_b2xx, 5, 2, fake_payload)?;
            assert!(got.is_empty(), "{fake_part} must be refused, got {got}");
        }

        // 2. SMBJ family: accept SMBJ22CA-13-F and SMBJ22A-13-F; reject SMBJ800CA-13-F,
        //    SMBJ65.2CA-13-F, SMBJAECA-13-F, SMBJ200A-13-F.
        let doc_smbj = format!(
            "{}{}",
            page_text(
                2,
                "Electrical Characteristics\n\
                 Part Number VRWM VBRmin VBRmax IR VC IPP Marking\n\
                 SMBJ5.0(C)A 5.0 6.40 7.00 800 9.2 65.2 AE KE 200\n\
                 SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX\n"
            ),
            page_text(
                5,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 SMBJXXX(C)A-13-F 3,000/Tape & Reel\n"
            )
        );
        let ok_smbj_ca = submit_scheme(
            "Diodes Incorporated SMBJ22CA-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22CA-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":2},
                {"text":"CA-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_smbj_ca, "SMBJ22CA-13-F");
        let ok_smbj_a = submit_scheme(
            "Diodes Incorporated SMBJ22A-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22A-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":2},
                {"text":"A-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_smbj_a, "SMBJ22A-13-F");
        let ok_smbj_fill = submit_scheme(
            "Diodes Incorporated SMBJ22A-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22A-13-F","segments":[
                {"text":"SMBJ","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5},
                {"text":"22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":2},
                {"text":"A-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_smbj_fill, "SMBJ22A-13-F");

        for (fake_part, fake_mid, suffix) in [
            ("Diodes Incorporated SMBJ800CA-13-F", "800", "CA-13-F"),
            ("Diodes Incorporated SMBJ65.2CA-13-F", "65.2", "CA-13-F"),
            ("Diodes Incorporated SMBJAECA-13-F", "AE", "CA-13-F"),
            ("Diodes Incorporated SMBJ200A-13-F", "200", "A-13-F"),
        ] {
            let payload = format!(
                r#"{{"value":"{}","segments":[
                    {{"text":"SMBJ","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}},
                    {{"text":"{fake_mid}","quote":"SMBJ5.0(C)A 5.0 6.40 7.00 800 9.2 65.2 AE KE 200","page":2}},
                    {{"text":"{suffix}","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}}
                ]}}"#,
                crate::part_number(fake_part)
            );
            let got = submit_scheme(fake_part, &doc_smbj, 5, 2, &payload)?;
            assert!(got.is_empty(), "{fake_part} must be refused, got {got}");
        }

        // 3. 1479 BSS138-7-F-3000: marking legend must NOT trigger ordering scheme, and bare "3000" rejected.
        let p_1479_marking = page_text(
            1,
            "Ordering Information\n\
             Part Number Package Packing\n\
             BSS138-7-F SOT23 3000 / Tape & Reel\n\
             Marking Information\n\
             K38 = Product Type Marking Code\n\
             YM = Date Code Marking\n\
             Y = Year (ex: U = 2007)\n\
             M = Month (ex: 9 = September)\n",
        );
        let tok_1479 = pages_of(&p_1479_marking);
        assert!(
            !page_has_ordering_scheme(
                &tok_1479[0],
                &p_1479_marking,
                "Diodes Incorporated BSS138-7-F-3000"
            ),
            "1479 p. 1 with marking legend must NOT be classified as an ordering scheme"
        );
        let got_bss = submit_scheme(
            "Diodes Incorporated BSS138-7-F-3000",
            &p_1479_marking,
            1,
            3,
            r#"{"value":"BSS138-7-F-3000","segments":[
                {"text":"BSS138-7-F","quote":"BSS138-7-F SOT23 3000 / Tape & Reel","page":1},
                {"text":"-","quote":"BSS138-7-F","page":1},
                {"text":"3000","quote":"3000","page":1}
            ]}"#,
        )?;
        assert!(
            got_bss.is_empty(),
            "BSS138-7-F-3000 must be refused, got {got_bss}"
        );

        // 4. AP2151WG-7: citing `5` from `2.7 5 5.5 V` must be strictly refused.
        let doc_ap21 = format!(
            "{}{}",
            page_text(
                2,
                "Electrical Characteristics\n\
                 Input Voltage 2.7 5 5.5 V\n"
            ),
            page_text(
                8,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 AP21X1WG-7 3,000/Tape & Reel\n"
            )
        );
        let got_ap21 = submit_scheme(
            "Diodes Incorporated AP2151WG-7",
            &doc_ap21,
            8,
            5,
            r#"{"value":"AP2151WG-7","segments":[
                {"text":"AP21","quote":"AP21X1WG-7 3,000/Tape & Reel","page":8},
                {"text":"5","quote":"Input Voltage 2.7 5 5.5 V","page":2},
                {"text":"1WG-7","quote":"AP21X1WG-7 3,000/Tape & Reel","page":8}
            ]}"#,
        )?;
        assert!(
            got_ap21.is_empty(),
            "AP2151WG-7 from 2.7 5 5.5 V must be refused, got {got_ap21}"
        );
        Ok(())
    }

    #[test]
    fn rc2b_must_fix_2_and_should_fix_order_code_regressions() -> Result<(), String> {
        // 2A. 1369 AP3015AKTR-G1: compliance sub-header `Lead Free / Green` skipped without extending
        //     `cols`, and sibling hyphenated stem settles as G1 (never offers E1 as marking).
        let p_1369 = page_text(
            12,
            "Ordering Information\n\
             Part Number Marking ID Packing\n\
             Lead Free Green Lead Free Green\n\
             AP3015AKTR-E1 AP3015AKTR-G1 E6F G6F Tape & Reel\n",
        );
        let mut st_1369 = crate::tests::started("Diodes Incorporated AP3015AKTR-G1")?;
        st_1369.pages.document = "ap3015a.pdf".into();
        st_1369.pages.ordering = 12;
        let dec_1369 = number_decision(&st_1369, &p_1369, 12);
        assert!(
            single_verified(&dec_1369).is_some(),
            "1369 AP3015AKTR-G1 must settle cleanly: {:?}",
            dec_1369.candidates
        );
        assert!(
            !dec_1369
                .candidates
                .iter()
                .any(|c| c.value == "AP3015AKTR-E1"),
            "1369 must never offer AP3015AKTR-E1 as marking resolution: {:?}",
            dec_1369.candidates
        );
        let _ = settle_number(&mut st_1369, dec_1369);
        assert_eq!(st_1369.mpn, "AP3015AKTR-G1");

        // Negative control: `2N3906 2N3905 TO-92` remains unaffected (2N3905 still treated as Marking).
        let p_2n = page_text(
            1,
            "Ordering Information\n\
             Part Number Marking Package\n\
             2N3906 2N3905 TO-92\n",
        );
        let mut st_2n = crate::tests::started("Vendor 2N3905")?;
        st_2n.pages.document = "2n.pdf".into();
        st_2n.pages.ordering = 1;
        let dec_2n = number_decision(&st_2n, &p_2n, 1);
        assert!(
            single_verified(&dec_2n).is_none(),
            "2N3905 in Marking column must not auto-settle as Identity: {:?}",
            dec_2n.candidates
        );

        // 2B. 0240 ATmega8-16AU vertical single-chunk lines settle while AVR package codes do NOT.
        let p_avr = page_text(
            290,
            "Ordering Information\n\
             Speed (MHz) Power Supply Ordering Code Package Operation Range\n\
             16\n\
             4.5 - 5.5V\n\
             ATmega8-16AU\n\
             32A\n\
             28P3\n\
             32M1-A\n\
             14S1\n\
             Industrial (-40°C to 85°C)\n",
        );
        let mut st_avr = crate::tests::started("Microchip ATmega8-16AU")?;
        st_avr.pages.document = "atmega8.pdf".into();
        st_avr.pages.ordering = 290;
        let dec_avr = number_decision(&st_avr, &p_avr, 290);
        assert!(
            single_verified(&dec_avr).is_some(),
            "0240 ATmega8-16AU vertical line must settle: {:?}",
            dec_avr.candidates
        );
        let _ = settle_number(&mut st_avr, dec_avr);
        assert_eq!(st_avr.mpn, "ATmega8-16AU");
        for pkg_code in ["32A", "28P3", "32M1-A", "14S1"] {
            let mut st_pkg = crate::tests::started(&format!("Microchip {pkg_code}"))?;
            st_pkg.pages.document = "atmega8.pdf".into();
            st_pkg.pages.ordering = 290;
            let dec_pkg = number_decision(&st_pkg, &p_avr, 290);
            assert!(
                single_verified(&dec_pkg).is_none(),
                "AVR package code {pkg_code} must NOT match as Identity: {:?}",
                dec_pkg.candidates
            );
        }

        // 2C. 1362 1N4448W-E3-08 with trailing `AEC-Q101` and Yes/No column settles.
        let p_1362 = page_text(
            1,
            "ORDERING INFORMATION\n\
             PACKAGE ORDERING CODE AEC-Q101\n\
             1N4448W-E3-08 No 3000\n",
        );
        let mut st_1362 = crate::tests::started("Vishay 1N4448W-E3-08")?;
        st_1362.pages.document = "1n4448w.pdf".into();
        st_1362.pages.ordering = 1;
        let dec_1362 = number_decision(&st_1362, &p_1362, 1);
        assert!(
            single_verified(&dec_1362).is_some(),
            "1362 1N4448W-E3-08 must settle: {:?}",
            dec_1362.candidates
        );
        let _ = settle_number(&mut st_1362, dec_1362);
        assert_eq!(st_1362.mpn, "1N4448W-E3-08");

        // 2D. 3102 AT24CS01-SSHM-T with 3-word `Atmel Ordering Code` header settles.
        let p_3102 = page_text(
            14,
            "Ordering Information\n\
             Atmel Ordering Code Package Operation Range\n\
             AT24CS01-SSHM-T 8S1 Industrial\n",
        );
        let mut st_3102 = crate::tests::started("Microchip AT24CS01-SSHM-T")?;
        st_3102.pages.document = "at24cs01.pdf".into();
        st_3102.pages.ordering = 14;
        let dec_3102 = number_decision(&st_3102, &p_3102, 14);
        assert!(
            single_verified(&dec_3102).is_some(),
            "3102 AT24CS01-SSHM-T must settle: {:?}",
            dec_3102.candidates
        );
        let _ = settle_number(&mut st_3102, dec_3102);
        assert_eq!(st_3102.mpn, "AT24CS01-SSHM-T");

        // 2E. 1651 FR107G: `Note:` line terminates active ordering table so FR107G settles.
        let p_1651 = page_text(
            1,
            "ORDERING INFORMATION\n\
             PART NO. PACKAGE PACKING\n\
             FR1xG DO-41 5,000 / Tape & Reel\n\
             Note: x defines voltage from 50V (FR101G) to 1000V (FR107G)\n",
        );
        let mut st_1651 = crate::tests::started("Taiwan Semiconductor FR107G")?;
        st_1651.pages.document = "fr107g.pdf".into();
        st_1651.pages.ordering = 1;
        let dec_1651 = number_decision(&st_1651, &p_1651, 1);
        assert!(
            single_verified(&dec_1651).is_some(),
            "1651 FR107G after Note: must settle: {:?}",
            dec_1651.candidates
        );
        let _ = settle_number(&mut st_1651, dec_1651);
        assert_eq!(st_1651.mpn, "FR107G");
        Ok(())
    }

    #[test]
    fn rc2b_claimed_fix_gaps_f12_f1_f7_f14() -> Result<(), String> {
        let submit_scheme = |part: &str,
                             doc: &str,
                             ord_page: u32,
                             terminals: u32,
                             payload: &str|
         -> Result<String, String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ord_page;
            st.ordering_scheme_page = ord_page;
            st.terminals = terminals;
            st.asking = Some(scheme_number_decision(&st, ord_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc)]));
            let _ = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:ds".into(),
                &view,
                None,
                false,
            );
            Ok(st.mpn)
        };

        // F12. 2962 BZV55B5V1 L0G: single lowercase `x` template + space separator + canonical spacing.
        assert_eq!(
            template_literal_parts("BZV55Bx"),
            Some(("bzv55b".into(), String::new()))
        );
        assert_eq!(
            template_literal_parts("FR1xG"),
            Some(("fr1".into(), "g".into()))
        );
        assert_eq!(template_literal_parts("5x5"), None);
        assert_eq!(template_literal_parts("MAX232"), None);
        assert!(is_literal_separator(" "));
        assert!(matches_requested_order_code(
            "Taiwan Semiconductor BZV55B5V1 L0G",
            "BZV55B5V1L0G"
        ));

        let doc_2962 = format!(
            "{}{}",
            page_text(
                1,
                "ORDERING INFORMATION\n\
                 PART NO. PACKAGE PACKING\n\
                 BZV55Bx L0G MiniMELF 2,500 / Tape & Reel\n"
            ),
            page_text(
                2,
                "Electrical Characteristics\n\
                 BZV55B5V1 5.1 4.99 5.21\n"
            )
        );
        let ok_2962_sp = submit_scheme(
            "Taiwan Semiconductor BZV55B5V1 L0G",
            &doc_2962,
            1,
            2,
            r#"{"value":"BZV55B5V1 L0G","segments":[
                {"text":"BZV55B5V1","quote":"BZV55B5V1 5.1 4.99 5.21","page":2},
                {"text":" ","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1},
                {"text":"L0G","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1}
            ]}"#,
        )?;
        assert_eq!(ok_2962_sp, "BZV55B5V1 L0G");
        let ok_2962_compact = submit_scheme(
            "Taiwan Semiconductor BZV55B5V1 L0G",
            &doc_2962,
            1,
            2,
            r#"{"segments":[
                {"text":"BZV55B","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1},
                {"text":"5V1","quote":"BZV55B5V1 5.1 4.99 5.21","page":2},
                {"text":"L0G","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1}
            ]}"#,
        )?;
        assert_eq!(ok_2962_compact, "BZV55B5V1 L0G");

        // F1. 2507/2825 ROHM `llPackaging specifications` + `Taping code` + `Basic ordering unit`.
        let p_rohm = page_text(
            4,
            "llPackaging specifications\n\
             Type 2SC4081\n\
             Taping code T106\n\
             Basic ordering unit 3000\n",
        );
        let tok_rohm = pages_of(&p_rohm);
        assert!(page_has_ordering_heading_extended(&tok_rohm[0].words));
        assert!(page_has_ordering_table_continuation(&p_rohm));
        assert!(page_has_ordering_scheme(
            &tok_rohm[0],
            &p_rohm,
            "ROHM 2SC4081T106"
        ));
        assert!(segment_quote_is_scheme_row(
            "T106",
            "Taping code T106",
            false
        ));

        // F1. 1141 Panasonic digitless company footer skipped by `page_is_header_only_sparse`.
        let p_pana = "www.industrial.panasonic.com\n\
                      Panasonic Industry Co., Ltd. Electromechanical Control Business Division\n\
                      Page 6\n\
                      CAD\n";
        assert!(page_is_header_only_sparse(p_pana));

        // F1. 1421 NorComp `009` accepted on 9-pin connector, `015` strictly rejected on 9-pin.
        let p_1421 = page_text(
            1,
            "ORDERING INFORMATION\n\
             182-YYY-113R531\n\
             182 = SERIES\n\
             POSITIONS\n\
             009 015 025 037 050\n\
             113R531 = GOLD PLATING TERMINATION\n",
        );
        let ok_1421 = submit_scheme(
            "NorComp 182-009-113R531",
            &p_1421,
            1,
            9,
            r#"{"value":"182-009-113R531","segments":[
                {"text":"182-","quote":"182-YYY-113R531","page":1},
                {"text":"009","quote":"009 015 025 037 050","page":1},
                {"text":"-113R531","quote":"182-YYY-113R531","page":1}
            ]}"#,
        )?;
        assert_eq!(ok_1421, "182-009-113R531");
        let bad_1421 = submit_scheme(
            "NorComp 182-015-113R531",
            &p_1421,
            1,
            9,
            r#"{"value":"182-015-113R531","segments":[
                {"text":"182-","quote":"182-YYY-113R531","page":1},
                {"text":"015","quote":"015 025 037 050","page":1},
                {"text":"-113R531","quote":"182-YYY-113R531","page":1}
            ]}"#,
        )?;
        assert!(
            bad_1421.is_empty(),
            "015 on 9-pin connector must be rejected, got {bad_1421}"
        );

        // F7. 1642 MCC `MMSS8050-H-TP` accepted via `Part Number-TP`; `MMSS9999-TP` strictly refused.
        let doc_mcc = format!(
            "{}{}",
            page_text(
                1,
                "Electrical Characteristics\n\
                 MMSS8050-H 25 1.5 160\n"
            ),
            page_text(
                4,
                "Packing Information\n\
                 Part Number-TP Tape & Reel 3Kpcs/Reel\n"
            )
        );
        let ok_mcc = submit_scheme(
            "MCC MMSS8050-H-TP",
            &doc_mcc,
            4,
            3,
            r#"{"value":"MMSS8050-H-TP","segments":[
                {"text":"MMSS8050-H","quote":"MMSS8050-H 25 1.5 160","page":1},
                {"text":"-TP","quote":"Part Number-TP Tape & Reel 3Kpcs/Reel","page":4}
            ]}"#,
        )?;
        assert_eq!(ok_mcc, "MMSS8050-H-TP");
        let bad_mcc = submit_scheme(
            "MCC MMSS9999-TP",
            &doc_mcc,
            4,
            3,
            r#"{"value":"MMSS9999-TP","segments":[
                {"text":"MMSS9999","quote":"Part Number-TP Tape & Reel 3Kpcs/Reel","page":4},
                {"text":"-TP","quote":"Part Number-TP Tape & Reel 3Kpcs/Reel","page":4}
            ]}"#,
        )?;
        assert!(
            bad_mcc.is_empty(),
            "MMSS9999-TP must be refused, got {bad_mcc}"
        );

        // F7. 2934 Vishay `UF4004-E3/54` accepted via `ORDERING INFORMATION (Example)`; `UF4009-E3/54` refused.
        let doc_uf = format!(
            "{}{}",
            page_text(
                1,
                "Maximum Ratings\n\
                 SYMBOL UF4001 UF4002 UF4003 UF4004 UF4005 UF4006 UF4007 UNIT\n\
                 VRRM 50 100 200 400 600 800 1000 V\n"
            ),
            page_text(
                2,
                "ORDERING INFORMATION (Example)\n\
                 PREFERRED P/N UNIT WEIGHT (g) PREFERRED PACKAGE CODE BASE QUANTITY DELIVERY MODE\n\
                 UF4001-E3/54 0.33 54 5500 13\" diameter paper tape and reel\n"
            )
        );
        let ok_uf = submit_scheme(
            "Vishay UF4004-E3/54",
            &doc_uf,
            2,
            2,
            r#"{"value":"UF4004-E3/54","segments":[
                {"text":"UF4004","quote":"SYMBOL UF4001 UF4002 UF4003 UF4004 UF4005 UF4006 UF4007 UNIT","page":1},
                {"text":"-E3/54","quote":"UF4001-E3/54 0.33 54 5500 13\" diameter paper tape and reel","page":2}
            ]}"#,
        )?;
        assert_eq!(ok_uf, "UF4004-E3/54");
        let bad_uf = submit_scheme(
            "Vishay UF4009-E3/54",
            &doc_uf,
            2,
            2,
            r#"{"value":"UF4009-E3/54","segments":[
                {"text":"UF4009","quote":"SYMBOL UF4001 UF4002 UF4003 UF4004 UF4005 UF4006 UF4007 UNIT","page":1},
                {"text":"-E3/54","quote":"UF4001-E3/54 0.33 54 5500 13\" diameter paper tape and reel","page":2}
            ]}"#,
        )?;
        assert!(
            bad_uf.is_empty(),
            "UF4009-E3/54 must be refused, got {bad_uf}"
        );

        // F14. 1959 `12.88785` under `"Part Nr."` + `"Field of Application"` settles cleanly.
        let p_1959 = page_text(
            1,
            "Ordering Information\n\
             Part Nr. Field of Application\n\
             12.88785 Industrial\n",
        );
        let mut st_1959 = crate::tests::started("Vendor 12.88785")?;
        st_1959.pages.document = "1959.pdf".into();
        st_1959.pages.ordering = 1;
        let dec_1959 = number_decision(&st_1959, &p_1959, 1);
        assert!(
            single_verified(&dec_1959).is_some(),
            "1959 12.88785 under Part Nr. must settle: {:?}",
            dec_1959.candidates
        );
        let _ = settle_number(&mut st_1959, dec_1959);
        assert_eq!(st_1959.mpn, "12.88785");
        Ok(())
    }

    #[test]
    fn rc3_mandatory_template_chars_and_remaining_order_codes() -> Result<(), String> {
        let submit_scheme = |part: &str,
                             doc: &str,
                             ord_page: u32,
                             terminals: u32,
                             payload: &str|
         -> Result<String, String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ord_page;
            st.ordering_scheme_page = ord_page;
            st.terminals = terminals;
            st.asking = Some(scheme_number_decision(&st, ord_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc)]));
            let _ = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:ds".into(),
                &view,
                None,
                false,
            );
            Ok(st.mpn)
        };

        // Direct unit checks on `composed_matches_template`.
        assert!(!composed_matches_template(
            "smbj22-13-f",
            "smbj",
            "(c)a-13-f"
        ));
        assert!(!composed_matches_template(
            "smbj22c-13-f",
            "smbj",
            "(c)a-13-f"
        ));
        assert!(composed_matches_template(
            "smbj22a-13-f",
            "smbj",
            "(c)a-13-f"
        ));
        assert!(composed_matches_template(
            "smbj22ca-13-f",
            "smbj",
            "(c)a-13-f"
        ));
        assert!(!composed_matches_template("b240-13-f", "b2", "a-13-f"));
        assert!(composed_matches_template("b240a-13-f", "b2", "a-13-f"));
        assert!(composed_matches_template("bzv55b5v1 l0g", "bzv55b", ""));
        assert!(composed_matches_template("esd5z3.3t1g", "esd5z", "t1g"));
        assert!(composed_matches_template("ap2161wg-7", "ap21", "1wg-7"));
        assert!(composed_matches_template("pz254v-11-04p", "pz254v-11-", ""));

        // 1. Must Fix #3: enforce mandatory fixed template characters outside `(...)`.
        let doc_smbj = format!(
            "{}{}",
            page_text(
                3,
                "Electrical Characteristics\n\
                 SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX\n"
            ),
            page_text(
                5,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 SMBJXXX(C)A-13-F 3,000/Tape & Reel\n\
                 C = Bidirectional\n"
            )
        );
        // Reject SMBJ22-13-F (omits mandatory `A` in `SMBJXXX(C)A-13-F`).
        let bad_smbj_no_a = submit_scheme(
            "Diodes Incorporated SMBJ22-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":3},
                {"text":"-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert!(
            bad_smbj_no_a.is_empty(),
            "SMBJ22-13-F omitting mandatory A must be refused, got {bad_smbj_no_a}"
        );
        // Reject SMBJ22C-13-F (omits mandatory `A` while keeping optional `C`).
        let bad_smbj_c_no_a = submit_scheme(
            "Diodes Incorporated SMBJ22C-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22C-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":3},
                {"text":"C","quote":"C = Bidirectional","page":5},
                {"text":"-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert!(
            bad_smbj_c_no_a.is_empty(),
            "SMBJ22C-13-F omitting mandatory A must be refused, got {bad_smbj_c_no_a}"
        );
        // Accept SMBJ22A-13-F and SMBJ22CA-13-F.
        let ok_smbj_a = submit_scheme(
            "Diodes Incorporated SMBJ22A-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22A-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":3},
                {"text":"A-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_smbj_a, "SMBJ22A-13-F");
        let ok_smbj_ca = submit_scheme(
            "Diodes Incorporated SMBJ22CA-13-F",
            &doc_smbj,
            5,
            2,
            r#"{"value":"SMBJ22CA-13-F","segments":[
                {"text":"SMBJ22","quote":"SMBJ22(C)A 22.0 24.4 26.9 1.0 35.5 16.9 BX LX","page":3},
                {"text":"CA-13-F","quote":"SMBJXXX(C)A-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_smbj_ca, "SMBJ22CA-13-F");

        // B240-13-F vs B240A-13-F against `B2xxA-13-F`.
        let doc_b240 = format!(
            "{}{}",
            page_text(
                2,
                "Maximum Ratings\n\
                 Characteristic Symbol B220/A B230/A B240/A Unit\n"
            ),
            page_text(
                5,
                "Ordering Information\n\
                 Part Number Packaging\n\
                 B2xxA-13-F 3,000/Tape & Reel\n"
            )
        );
        let bad_b240 = submit_scheme(
            "Diodes Incorporated B240-13-F",
            &doc_b240,
            5,
            2,
            r#"{"value":"B240-13-F","segments":[
                {"text":"B240","quote":"B240/A","page":2},
                {"text":"-13-F","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert!(
            bad_b240.is_empty(),
            "B240-13-F omitting mandatory A in B2xxA-13-F must be refused, got {bad_b240}"
        );
        let ok_b240a = submit_scheme(
            "Diodes Incorporated B240A-13-F",
            &doc_b240,
            5,
            2,
            r#"{"value":"B240A-13-F","segments":[
                {"text":"B240A","quote":"B240/A","page":2},
                {"text":"-13-F","quote":"B2xxA-13-F 3,000/Tape & Reel","page":5}
            ]}"#,
        )?;
        assert_eq!(ok_b240a, "B240A-13-F");

        // BZV55B5V1 L0G continues to pass.
        let doc_bzv = format!(
            "{}{}",
            page_text(
                1,
                "ORDERING INFORMATION\n\
                 PART NO. PACKAGE PACKING\n\
                 BZV55Bx L0G MiniMELF 2,500 / Tape & Reel\n"
            ),
            page_text(2, "Electrical Characteristics\nBZV55B5V1 5.1 4.99 5.21\n")
        );
        let ok_bzv = submit_scheme(
            "Taiwan Semiconductor BZV55B5V1 L0G",
            &doc_bzv,
            1,
            2,
            r#"{"value":"BZV55B5V1 L0G","segments":[
                {"text":"BZV55B5V1","quote":"BZV55B5V1 5.1 4.99 5.21","page":2},
                {"text":" ","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1},
                {"text":"L0G","quote":"BZV55Bx L0G MiniMELF 2,500 / Tape & Reel","page":1}
            ]}"#,
        )?;
        assert_eq!(ok_bzv, "BZV55B5V1 L0G");

        // Space-split multi-placeholder template (`182-YYY-1 1 3RYY 1`) continues to pass.
        let p_182_split = page_text(
            1,
            "ORDERING INFORMATION\n\
             182-YYY-1 1 3RYY 1\n\
             POSITIONS\n\
             009 015 025\n\
             113 = GOLD PLATING\n\
             R43 = CONTACT OPTION\n\
             1 = TRAY\n",
        );
        let ok_182_split = submit_scheme(
            "NorComp 182-009-113R431",
            &p_182_split,
            1,
            9,
            r#"{"value":"182-009-113R431","segments":[
                {"text":"182-","quote":"182-YYY-1 1 3RYY 1","page":1},
                {"text":"009","quote":"009 015 025","page":1},
                {"text":"-","quote":"182-YYY-1 1 3RYY 1","page":1},
                {"text":"113","quote":"113 = GOLD PLATING","page":1},
                {"text":"R43","quote":"R43 = CONTACT OPTION","page":1},
                {"text":"1","quote":"1 = TRAY","page":1}
            ]}"#,
        )?;
        assert_eq!(ok_182_split, "182-009-113R431");

        // 2. Should Fix #2: last 4 order codes auto-settling cleanly.
        // 2371: B5817WS-TP under `Ordering Product Name Device Marking Code Reel Size Packing Type Qty/Reel`.
        let p_2371 = page_text(
            4,
            "Ordering Information\n\
             Ordering Product Name Device Marking Code Reel Size Packing Type Qty/Reel\n\
             B5817WS-TP SJ 7\" Tape & Reel 3,000\n",
        );
        let mut st_2371 = crate::tests::started("MCC B5817WS-TP")?;
        st_2371.pages.document = "b5817ws.pdf".into();
        st_2371.pages.ordering = 4;
        let dec_2371 = number_decision(&st_2371, &p_2371, 4);
        assert!(
            single_verified(&dec_2371).is_some(),
            "2371 B5817WS-TP must auto-settle: {:?}",
            dec_2371.candidates
        );
        let _ = settle_number(&mut st_2371, dec_2371);
        assert_eq!(st_2371.mpn, "B5817WS-TP");

        // 0109: ATmega32U4-AU (`ATmega32U4-AU External XTAL`) under interior Ordering Code column.
        let p_0109 = page_text(
            415,
            "Ordering Information\n\
             Speed (MHz) Power Supply Ordering Code Default Clock Source Package Operational Range\n\
             ATmega32U4-AU External XTAL\n\
             44ML Industrial\n\
             44PW Industrial\n",
        );
        let mut st_0109 = crate::tests::started("Microchip ATmega32U4-AU")?;
        st_0109.pages.document = "atmega32u4.pdf".into();
        st_0109.pages.ordering = 415;
        let dec_0109 = number_decision(&st_0109, &p_0109, 415);
        assert!(
            single_verified(&dec_0109).is_some(),
            "0109 ATmega32U4-AU must auto-settle: {:?}",
            dec_0109.candidates
        );
        let _ = settle_number(&mut st_0109, dec_0109);
        assert_eq!(st_0109.mpn, "ATmega32U4-AU");
        for pkg_code in ["44ML", "44PW"] {
            let mut st_pkg = crate::tests::started(&format!("Microchip {pkg_code}"))?;
            st_pkg.pages.document = "atmega32u4.pdf".into();
            st_pkg.pages.ordering = 415;
            let dec_pkg = number_decision(&st_pkg, &p_0109, 415);
            assert!(
                single_verified(&dec_pkg).is_none(),
                "AVR package code {pkg_code} must remain rejected: {:?}",
                dec_pkg.candidates
            );
        }

        // 1393: ATmega32U2-AU (`ATmega32U2-AU 32A`) under interior Ordering Code column.
        let p_1393 = page_text(
            292,
            "Ordering Information\n\
             Speed (MHz) Power Supply Ordering Code Package Operation Range\n\
             ATmega32U2-AU 32A\n\
             32M1-A Industrial\n",
        );
        let mut st_1393 = crate::tests::started("Microchip ATmega32U2-AU")?;
        st_1393.pages.document = "atmega32u2.pdf".into();
        st_1393.pages.ordering = 292;
        let dec_1393 = number_decision(&st_1393, &p_1393, 292);
        assert!(
            single_verified(&dec_1393).is_some(),
            "1393 ATmega32U2-AU must auto-settle: {:?}",
            dec_1393.candidates
        );
        let _ = settle_number(&mut st_1393, dec_1393);
        assert_eq!(st_1393.mpn, "ATmega32U2-AU");
        for pkg_code in ["32A", "32M1-A"] {
            let mut st_pkg = crate::tests::started(&format!("Microchip {pkg_code}"))?;
            st_pkg.pages.document = "atmega32u2.pdf".into();
            st_pkg.pages.ordering = 292;
            let dec_pkg = number_decision(&st_pkg, &p_1393, 292);
            assert!(
                single_verified(&dec_pkg).is_none(),
                "AVR package code {pkg_code} must remain rejected: {:?}",
                dec_pkg.candidates
            );
        }

        // 2959: TIP31C stacked first row under `Part Number Marking Package Packing`.
        let p_2959 = page_text(
            1,
            "Ordering Information\n\
             Part Number Marking Package Packing\n\
             TIP31C\n\
             TIP31M\n\
             TO-220\n\
             Tube\n",
        );
        let mut st_2959 = crate::tests::started("onsemi TIP31C")?;
        st_2959.pages.document = "tip31c.pdf".into();
        st_2959.pages.ordering = 1;
        let dec_2959 = number_decision(&st_2959, &p_2959, 1);
        assert!(
            single_verified(&dec_2959).is_some(),
            "2959 TIP31C stacked first row must auto-settle: {:?}",
            dec_2959.candidates
        );
        let _ = settle_number(&mut st_2959, dec_2959);
        assert_eq!(st_2959.mpn, "TIP31C");
        // Negative control: second stacked line (`TIP31M`, Marking cell) must NOT auto-settle.
        let mut st_2959_mark = crate::tests::started("onsemi TIP31M")?;
        st_2959_mark.pages.document = "tip31c.pdf".into();
        st_2959_mark.pages.ordering = 1;
        let dec_2959_mark = number_decision(&st_2959_mark, &p_2959, 1);
        assert!(
            single_verified(&dec_2959_mark).is_none(),
            "stacked second row TIP31M (Marking) must NOT auto-settle: {:?}",
            dec_2959_mark.candidates
        );
        Ok(())
    }

    #[test]
    fn g2_all_seven_buckets_positive_and_negative_controls() -> Result<(), String> {
        // --- Bucket 7: Tokenizer fixes (0437, 2706, 2679) ---
        assert_eq!(
            word_preserve_case("ATmega32U4-MU(1)(2)(3)"),
            "ATmega32U4-MU"
        );
        assert_eq!(word_preserve_case("EL817S1(TU)"), "EL817S1(TU");
        assert_eq!(word_preserve_case("Xvive5C1-R（"), "Xvive5C1-R");
        let l_2706 = split_line_tokens("Xvive5C1-R（ OPTO-ISOLATOR）").ok_or("l_2706")?;
        assert!(l_2706.orig_words.contains(&"Xvive5C1-R".to_string()));
        let l_2679 = split_line_tokens("PART NO.:MC-311D  http://example.com").ok_or("l_2679")?;
        assert_eq!(l_2679.words[0], "part");
        assert_eq!(l_2679.words[1], "no");
        assert_eq!(l_2679.words[2], "mc-311d");
        assert!(
            l_2679
                .words
                .iter()
                .any(|w| w.contains("http://example.com"))
        );

        let p_0437 = page_text(
            415,
            "Ordering Information\n\
             Ordering Code  Package\n\
             ATmega32U4-MU(1)(2)(3)  44ML\n",
        );
        let mut st_0437 = crate::tests::started("Microchip ATmega32U4-MU")?;
        st_0437.pages.document = "atmega.pdf".into();
        st_0437.pages.ordering = 415;
        let dec_0437 = number_decision(&st_0437, &p_0437, 415);
        assert!(
            single_verified(&dec_0437).is_some(),
            "0437: {:?}",
            dec_0437.candidates
        );

        let p_2679 = page_text(1, "PART NO.:MC-311D\nXvive5C1-R（ OPTO-ISOLATOR）\n");
        let mut st_2679 = crate::tests::started("Vendor MC-311D")?;
        st_2679.pages.document = "mc.pdf".into();
        st_2679.pages.ordering = 1;
        assert!(single_verified(&number_decision(&st_2679, &p_2679, 1)).is_some());
        let mut st_2706 = crate::tests::started("Xvive Xvive5C1-R")?;
        st_2706.pages.document = "xv.pdf".into();
        st_2706.pages.ordering = 1;
        assert!(single_verified(&number_decision(&st_2706, &p_2679, 1)).is_some());

        // --- Bucket 3: Base+suffix cells (2392) & SZ/ESD5ZxxxT1G (1685) ---
        let p_2392 = page_text(
            5,
            "Ordering Information\n\
             Base Part Number   Leadfree Suffix   Tape Suffix   Qty/Reel\n\
             PSM712             -LF               -T7           3000\n",
        );
        let tok_2392 = pages_of(&p_2392);
        assert!(page_has_ordering_scheme(
            &tok_2392[0],
            &p_2392,
            "ProTek PSM712-LF-T7"
        ));
        // Direct match on PSM712-LF-T7
        let mut st_2392 = crate::tests::started("ProTek PSM712-LF-T7")?;
        st_2392.pages.document = "psm712.pdf".into();
        st_2392.pages.ordering = 5;
        let dec_2392 = number_decision(&st_2392, &p_2392, 5);
        assert!(
            single_verified(&dec_2392).is_some(),
            "2392 direct: {:?}",
            dec_2392.candidates
        );
        // Composed scheme match on PSM712-LF-T7
        let run_scheme = |part: &str,
                          ord_page: u32,
                          doc_text: &str,
                          payload: &str|
         -> Result<(State, Vec<Request>), String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ord_page;
            st.ordering_scheme_page = ord_page;
            st.asking = Some(scheme_number_decision(&st, ord_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc_text)]));
            let reqs = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:ds".into(),
                &view,
                None,
                false,
            );
            Ok((st, reqs))
        };
        let (st_2392_s, _) = run_scheme(
            "ProTek PSM712-LF-T7",
            5,
            &p_2392,
            r#"{"value":"PSM712-LF-T7","segments":[
                {"text":"PSM712","quote":"PSM712             -LF               -T7"},
                {"text":"-LF","quote":"PSM712             -LF               -T7"},
                {"text":"-T7","quote":"PSM712             -LF               -T7"}
            ]}"#,
        )?;
        assert_eq!(st_2392_s.mpn, "PSM712-LF-T7");
        // Refused unprinted suffixes: PSM712-LF-T13, PSM712-ZZ
        for bad in ["ProTek PSM712-LF-T13", "ProTek PSM712-ZZ"] {
            let mut st_bad = crate::tests::started(bad)?;
            st_bad.pages.document = "psm712.pdf".into();
            st_bad.pages.ordering = 5;
            assert!(
                number_decision(&st_bad, &p_2392, 5).candidates.is_empty(),
                "{bad} must be refused"
            );
        }
        let (st_2392_bad, _) = run_scheme(
            "ProTek PSM712-LF-T13",
            5,
            &p_2392,
            r#"{"value":"PSM712-LF-T13","segments":[
                {"text":"PSM712","quote":"PSM712             -LF               -T7"},
                {"text":"-LF","quote":"PSM712             -LF               -T7"},
                {"text":"-T13","quote":"PSM712             -LF               -T7"}
            ]}"#,
        )?;
        assert!(st_2392_bad.mpn.is_empty());

        // 1685: SZ/ESD5ZxxxT1G template + spec/table row ESD5Z3.3T1G/T5G
        let p_1685_tmpl = "Ordering Information\nSZ/ESD5ZxxxT1G  SOD-523  Tape & Reel\n";
        assert!(page_has_code_template(p_1685_tmpl, "onsemi ESD5Z3.3T1G"));
        assert!(
            page_templates(p_1685_tmpl, "onsemi ESD5Z3.3T1G")
                .contains(&("esd5z".into(), "t1g".into()))
        );
        let p_1685_spec = page_text(
            2,
            "Electrical Characteristics\nESD5Z3.3T1G/T5G  ZE  3.3  5.0  10\n",
        );
        let mut st_1685 = crate::tests::started("onsemi ESD5Z3.3T1G")?;
        st_1685.pages.document = "esd5z.pdf".into();
        st_1685.pages.ordering = 2;
        assert!(single_verified(&number_decision(&st_1685, &p_1685_spec, 2)).is_some());
        for bad in ["onsemi ESD5Z3.3T3G", "onsemi ESD5Z9.9T1G"] {
            let mut st_bad = crate::tests::started(bad)?;
            st_bad.pages.document = "esd5z.pdf".into();
            st_bad.pages.ordering = 2;
            assert!(
                number_decision(&st_bad, &p_1685_spec, 2)
                    .candidates
                    .is_empty(),
                "{bad} must be refused"
            );
        }

        // --- Bucket 1: Series row + suffix (1986, 2318, 1596) ---
        let p_1986 = page_text(
            1,
            "ORDERING INFORMATION\n\
             1N4728A to 1N4764A -Series-TR  DO-41  Tape & Reel\n",
        );
        assert!(page_has_code_template(&p_1986, "Vishay 1N4728A-TR"));
        assert!(segment_in_printed_range(
            "1N4728A",
            "1N4728A to 1N4764A -Series-TR"
        ));
        assert!(segment_in_printed_range(
            "1N4740A",
            "1N4728A to 1N4764A -Series-TR"
        ));
        assert!(!segment_in_printed_range(
            "1N4799A",
            "1N4728A to 1N4764A -Series-TR"
        ));
        assert!(!segment_in_printed_range(
            "1N4728B",
            "1N4728A to 1N4764A -Series-TR"
        ));
        let (st_1986, _) = run_scheme(
            "Vishay 1N4740A-TR",
            1,
            &p_1986,
            r#"{"value":"1N4740A-TR","segments":[
                {"text":"1N4740A","quote":"1N4728A to 1N4764A -Series-TR"},
                {"text":"-TR","quote":"1N4728A to 1N4764A -Series-TR"}
            ]}"#,
        )?;
        assert_eq!(st_1986.mpn, "1N4740A-TR");
        for (bad_mpn, seg0, seg1) in [
            ("Vishay 1N4799A-TR", "1N4799A", "-TR"),
            ("Vishay 1N4728B-TR", "1N4728B", "-TR"),
            ("Vishay 1N4728A-ZZ", "1N4728A", "-ZZ"),
        ] {
            let payload = format!(
                r#"{{"value":"{}","segments":[{{"text":"{seg0}","quote":"1N4728A to 1N4764A -Series-TR"}},{{"text":"{seg1}","quote":"1N4728A to 1N4764A -Series-TR"}}]}}"#,
                crate::part_number(bad_mpn)
            );
            let (st_b, _) = run_scheme(bad_mpn, 1, &p_1986, &payload)?;
            assert!(st_b.mpn.is_empty(), "{bad_mpn} must be refused");
        }

        // --- Bucket 4: OMRON coil voltage (0883, 1381) ---
        assert!(template_literal_parts("G5V-1-@").is_some());
        assert!(template_literal_parts("info@omron.com").is_none());
        assert!(template_literal_parts("sales12@omron.com").is_none());
        let p_0883 = format!(
            "{}{}",
            page_text(
                1,
                "Model Number Legend\n\
                 G5V-1-@\n\
                 When ordering, add the rated coil voltage to the model number.\n\
                 Example: G5V-1 DC12\n"
            ),
            page_text(
                2,
                "Coil Ratings\n\
                 Rated voltage: 3 VDC, 5 VDC, 12 VDC, 24 VDC\n"
            )
        );
        let (st_0883, _) = run_scheme(
            "OMRON G5V-1 DC5",
            1,
            &p_0883,
            r#"{"value":"G5V-1 DC5","segments":[
                {"text":"G5V-1","quote":"G5V-1-@","page":1},
                {"text":" "},
                {"text":"DC5","quote":"Rated voltage: 3 VDC, 5 VDC, 12 VDC, 24 VDC","page":2}
            ]}"#,
        )?;
        assert_eq!(st_0883.mpn, "G5V-1 DC5");
        // Refused: G5V-1 DC7 (unlisted voltage) and G5V-1 AC5 (VDC != VAC)
        for (bad, seg) in [("OMRON G5V-1 DC7", "DC7"), ("OMRON G5V-1 AC5", "AC5")] {
            let payload = format!(
                r#"{{"value":"{}","segments":[{{"text":"G5V-1","quote":"G5V-1-@","page":1}},{{"text":" "}},{{"text":"{seg}","quote":"Rated voltage: 3 VDC, 5 VDC, 12 VDC, 24 VDC","page":2}}]}}"#,
                bad.strip_prefix("OMRON ").ok_or("bad omron prefix")?
            );
            let (st_b, _) = run_scheme(bad, 1, &p_0883, &payload)?;
            assert!(st_b.mpn.is_empty(), "{bad} must be refused");
        }

        // --- Bucket 5: Customer-specified frequency & load capacitance/ESR (1417, 2900, 2118, 2977) ---
        let p_1417 = format!(
            "{}{}",
            page_text(
                1,
                "ABM3 Ceramic SMD Crystal\n\
                 Frequency Range: 8.000 MHz to 50.000 MHz\n"
            ),
            page_text(
                2,
                "Part Identification\n\
                 ABM3 - Frequency - CL - D2Y - T\n\
                 Frequency in MHz: Please specify\n\
                 Load Capacitance: Please specify CL in pF (minimum 8pF)\n\
                 ESR: Customer specified (min 30)\n\
                 D2Y = -40 to +85 C\n\
                 T = Tape & Reel\n"
            )
        );
        let (st_1417, _) = run_scheme(
            "Abracon ABM3-16.000MHZ-D2Y-T",
            2,
            &p_1417,
            r#"{"value":"ABM3-16.000MHZ-D2Y-T","segments":[
                {"text":"ABM3","quote":"ABM3 - Frequency - CL - D2Y - T"},
                {"text":"-"},
                {"text":"16.000MHZ","quote":"Frequency in MHz: Please specify"},
                {"text":"-"},
                {"text":"D2Y","quote":"D2Y = -40 to +85 C"},
                {"text":"-"},
                {"text":"T","quote":"T = Tape & Reel"}
            ]}"#,
        )?;
        assert_eq!(st_1417.mpn, "ABM3-16.000MHZ-D2Y-T");
        // Out-of-range frequencies strictly refused!
        for bad_f in ["999.000MHZ", "1.000MHZ"] {
            let mpn = format!("ABM3-{bad_f}-D2Y-T");
            let payload = format!(
                r#"{{"value":"{mpn}","segments":[
                    {{"text":"ABM3","quote":"ABM3 - Frequency - CL - D2Y - T"}},
                    {{"text":"-"}},
                    {{"text":"{bad_f}","quote":"Frequency in MHz: Please specify"}},
                    {{"text":"-"}},
                    {{"text":"D2Y","quote":"D2Y = -40 to +85 C"}},
                    {{"text":"-"}},
                    {{"text":"T","quote":"T = Tape & Reel"}}
                ]}}"#
            );
            let (st_b, _) = run_scheme(&format!("Abracon {mpn}"), 2, &p_1417, &payload)?;
            assert!(st_b.mpn.is_empty(), "{mpn} must be refused as out-of-range");
        }
        // Load capacitance & ESR bounds
        assert!(customer_specified_segment_ok(
            "18",
            "Load Capacitance: Please specify CL in pF (minimum 8pF)",
            &p_1417,
            &p_1417
        ));
        assert!(!customer_specified_segment_ok(
            "4",
            "Load Capacitance: Please specify CL in pF (minimum 8pF)",
            &p_1417,
            &p_1417
        ));
        assert!(!customer_specified_segment_ok(
            "ZZ",
            "Load Capacitance: Please specify CL in pF (minimum 8pF)",
            &p_1417,
            &p_1417
        ));
        assert!(customer_specified_segment_ok(
            "R40",
            "ESR: Customer specified (min 30)",
            &p_1417,
            &p_1417
        ));
        assert!(!customer_specified_segment_ok(
            "R10",
            "ESR: Customer specified (min 30)",
            &p_1417,
            &p_1417
        ));

        // --- Bucket 6: Multi-placeholder (1635), Ordering Grid (1857), Selection-guide prefix (3048) ---
        let chunks_1635 = template_literal_chunks("172-EYY-21YRYY1").ok_or("chunks_1635")?;
        assert_eq!(chunks_1635, vec!["172-e", "-21", "r", "1"]);
        assert!(composed_matches_template_chunks(
            "172-e09-213r001",
            &chunks_1635
        ));
        assert!(!composed_matches_template_chunks(
            "172-e09-993r001",
            &chunks_1635
        ));
        assert!(!composed_matches_template_chunks(
            "172-e09-213x001",
            &chunks_1635
        ));
        assert!(!composed_matches_template_chunks(
            "172-e09-213r002",
            &chunks_1635
        ));
        // Never weaken SMBJ22-13-F / SMBJ22C-13-F!
        let chunks_smbj = template_literal_chunks("SMBJXXX(C)A-13-F").ok_or("chunks_smbj")?;
        assert!(composed_matches_template_chunks(
            "smbj22a-13-f",
            &chunks_smbj
        ));
        assert!(composed_matches_template_chunks(
            "smbj22ca-13-f",
            &chunks_smbj
        ));
        assert!(!composed_matches_template_chunks(
            "smbj22-13-f",
            &chunks_smbj
        ));
        assert!(!composed_matches_template_chunks(
            "smbj22c-13-f",
            &chunks_smbj
        ));

        // 1857: Ordering Grid fixed box `140` in `MEM2075-00-140-01-A`
        let p_1857 = page_text(
            2,
            "Ordering Grid\n\
             MEM2075 - 00 - 140 - 01 - A\n\
             00 = Standard\n\
             01 = Tape & Reel\n\
             A = Gold flash\n",
        );
        let (st_1857, _) = run_scheme(
            "GCT MEM2075-00-140-01-A",
            2,
            &p_1857,
            r#"{"value":"MEM2075-00-140-01-A","segments":[
                {"text":"MEM2075","quote":"MEM2075 - 00 - 140 - 01 - A"},
                {"text":"-"},
                {"text":"00","quote":"00 = Standard"},
                {"text":"-"},
                {"text":"140","quote":"MEM2075 - 00 - 140 - 01 - A"},
                {"text":"-"},
                {"text":"01","quote":"01 = Tape & Reel"},
                {"text":"-"},
                {"text":"A","quote":"A = Gold flash"}
            ]}"#,
        )?;
        assert_eq!(st_1857.mpn, "MEM2075-00-140-01-A");
        // Refused: MEM2075-00-999-01-A
        let (st_1857_bad, _) = run_scheme(
            "GCT MEM2075-00-999-01-A",
            2,
            &p_1857,
            r#"{"value":"MEM2075-00-999-01-A","segments":[
                {"text":"MEM2075","quote":"MEM2075 - 00 - 140 - 01 - A"},
                {"text":"-"},
                {"text":"00","quote":"00 = Standard"},
                {"text":"-"},
                {"text":"999","quote":"MEM2075 - 00 - 140 - 01 - A"},
                {"text":"-"},
                {"text":"01","quote":"01 = Tape & Reel"},
                {"text":"-"},
                {"text":"A","quote":"A = Gold flash"}
            ]}"#,
        )?;
        assert!(st_1857_bad.mpn.is_empty());

        // 3048: Selection-guide column-0 template prefix `6500-F00xx 1.0 7.0 —`
        let p_3048 = "Selection Guide\n6500-F00xx 1.0 7.0 —\n";
        assert!(is_cross_page_device_or_param_row(
            "6500-F00",
            "6500-F00xx 1.0 7.0 —",
            p_3048,
            &[]
        ));
        assert!(!is_cross_page_device_or_param_row(
            "6500-Z99",
            "6500-F00xx 1.0 7.0 —",
            p_3048,
            &[]
        ));
        assert!(!is_cross_page_device_or_param_row(
            "1.0",
            "6500-F00xx 1.0 7.0 —",
            p_3048,
            &[]
        ));
        Ok(())
    }

    #[test]
    fn g4_safe_artwork_page_image_route_and_strict_security_controls() -> Result<(), String> {
        // 1. Visual review settlement bug fix: confirming `visual_number_decision` NEVER
        //    produces `ok: true` / `Confidence::High` / `Status::Settled`.
        let mut st_vis = crate::tests::started("GenericCorp APA-102-256")?;
        st_vis.pages.document = "apa.pdf".into();
        st_vis.pages.ordering = 1;
        st_vis.asking = Some(visual_number_decision(&st_vis, 1));
        let vis_reqs = answered_by(
            &mut st_vis,
            "pub-number",
            r#"{"value":"APA-102-256"}"#,
            "agent",
        );
        let rec = vis_reqs
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for visual review")?;
        assert_eq!(rec.status, Status::Unverified);
        let ans = rec.answer.as_ref().ok_or("missing answer")?;
        assert_eq!(ans.by, "page_image");
        assert_eq!(ans.confidence, Confidence::Low);
        assert_eq!(ans.verified.len(), 1);
        assert_eq!(ans.verified[0].by, "page_image");
        assert!(!ans.verified[0].ok);
        assert!(
            st_vis
                .review_notes
                .iter()
                .any(|n| n.code == "part.number.page_image")
        );

        // 2. Early admissibility defers sparse artwork (0635 APA-102-256) and `\u{FFFD}` OCR
        //    pages, while keeping real complete sibling ordering tables & prose stops intact.
        let p_0635_sparse = page_text(2, "APA-102\n5050 SMD LED\nRev 1.0\n");
        let mut st_0635 = crate::tests::started("APA APA-102-256")?;
        st_0635.pages.document = "apa102.pdf".into();
        st_0635.pages.ordering = 2;
        assert_eq!(
            check_early_ordering_admissibility(&st_0635, &p_0635_sparse),
            EarlyOrderingCheck::Admissible
        );
        let p_ocr = page_text(2, "APA\u{FFFD}102\u{FFFD}256 LED module diagram\n");
        assert_eq!(
            check_early_ordering_admissibility(&st_0635, &p_ocr),
            EarlyOrderingCheck::Admissible
        );

        // 3. Strictly gated `from_image: true` on pub-number:
        //    (a) Case A: sparse artwork page -> accepted ONLY as Unverified / Low / page_image / ok:false.
        st_0635.asking = Some(Decision {
            id: "part/number".into(),
            kind: KIND_NUMBER.into(),
            question: "Confirm part number".into(),
            candidates: Vec::new(),
            answer: None,
            status: Status::Person,
        });
        let _ = answered_by(
            &mut st_0635,
            "pub-number",
            r#"{"value":"APA-102-256","from_image":true,"page":2,"quote":"APA-102-256 from artwork"}"#,
            "agent",
        );
        let view_0635 = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            p_0635_sparse.as_str(),
        )]));
        let reqs_a = replied(
            &mut st_0635,
            "pub-verify-scheme",
            "blob:0635".into(),
            &view_0635,
            None,
            false,
        );
        assert_eq!(st_0635.mpn, "APA-102-256");
        let rec_a = reqs_a
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for Case A")?;
        assert_eq!(rec_a.status, Status::Unverified);
        let ans_a = rec_a.answer.as_ref().ok_or("missing ans_a")?;
        assert_eq!(ans_a.by, "page_image");
        assert_eq!(ans_a.confidence, Confidence::Low);
        assert!(!ans_a.verified[0].ok);
        assert!(
            st_0635
                .review_notes
                .iter()
                .any(|n| n.code == "part.number.page_image")
        );

        //    (b) Case B: `\u{FFFD}` OCR corruption -> accepted as Unverified / Low / page_image.
        let mut st_ocr = crate::tests::started("APA APA-102-256")?;
        st_ocr.pages.document = "apa102.pdf".into();
        st_ocr.pages.ordering = 2;
        st_ocr.asking = Some(scheme_number_decision(&st_ocr, 2));
        let _ = answered_by(
            &mut st_ocr,
            "pub-number",
            r#"{"value":"APA-102-256","segments":[
                {"text":"APA-102","quote":"APA-102 from OCR image","from_image":true,"page":2},
                {"text":"-","from_image":true,"page":2},
                {"text":"256","quote":"256 from OCR image","from_image":true,"page":2}
            ]}"#,
            "agent",
        );
        let view_ocr = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            p_ocr.as_str(),
        )]));
        let reqs_b = replied(
            &mut st_ocr,
            "pub-verify-scheme",
            "blob:ocr".into(),
            &view_ocr,
            None,
            false,
        );
        assert_eq!(st_ocr.mpn, "APA-102-256");
        let rec_b = reqs_b
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for Case B")?;
        assert_eq!(rec_b.status, Status::Unverified);
        let ans_b = rec_b.answer.as_ref().ok_or("missing ans_b")?;
        assert_eq!(ans_b.by, "page_image");
        assert!(!ans_b.verified[0].ok);

        //    (c) Case C: `default_is_scheme` with >=1 text-verified segment + unsearchable artwork page.
        let doc_c = format!(
            "{}{}",
            page_text(
                10,
                "Ordering Information Scheme\n\
                 ABC123 = Base series\n\
                 T = Tape & Reel\n"
            ),
            page_text(11, "")
        );
        let mut st_c = crate::tests::started("Vendor ABC123-X9-T")?;
        st_c.pages.document = "c.pdf".into();
        st_c.pages.ordering = 10;
        st_c.ordering_scheme_page = 10;
        st_c.asking = Some(scheme_number_decision(&st_c, 10));
        let _ = answered_by(
            &mut st_c,
            "pub-number",
            r#"{"value":"ABC123-X9-T","segments":[
                {"text":"ABC123","quote":"ABC123 = Base series","page":10},
                {"text":"-","page":10,"from_image":true},
                {"text":"X9","quote":"X9 option from diagram","page":11,"from_image":true},
                {"text":"-","page":10,"from_image":true},
                {"text":"T","quote":"T = Tape & Reel","page":10}
            ]}"#,
            "agent",
        );
        let view_c = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            doc_c.as_str(),
        )]));
        let reqs_c = replied(
            &mut st_c,
            "pub-verify-scheme",
            "blob:c".into(),
            &view_c,
            None,
            false,
        );
        assert_eq!(st_c.mpn, "ABC123-X9-T");
        let rec_c = reqs_c
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for Case C")?;
        assert_eq!(rec_c.status, Status::Unverified);
        assert_eq!(
            rec_c.answer.as_ref().map(|a| a.by.as_str()),
            Some("page_image")
        );

        // 4. STRICT SECURITY NEGATIVE CONTROLS: `from_image: true` MUST NEVER accept fake codes
        //    on complete text order-code tables or searchable non-artwork scheme pages, nor omit
        //    mandatory template characters, nor contradict drafted package/pin count!
        let p_lm393 = page_text(
            1,
            "Ordering Information\n\
             Part Number  Package  Shipping\n\
             LM393NG      PDIP-8   50 / Rail\n\
             LM393DR      SOIC-8   2500 / Reel\n",
        );
        let mut st_fake1 = crate::tests::started("onsemi LM393N7")?;
        st_fake1.pages.document = "lm393.pdf".into();
        st_fake1.pages.ordering = 1;
        st_fake1.asking = Some(scheme_number_decision(&st_fake1, 1));
        let _ = answered_by(
            &mut st_fake1,
            "pub-number",
            r#"{"value":"LM393N7","from_image":true,"page":1,"quote":"LM393N7"}"#,
            "agent",
        );
        let view_lm = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            p_lm393.as_str(),
        )]));
        let _ = replied(
            &mut st_fake1,
            "pub-verify-scheme",
            "blob:lm".into(),
            &view_lm,
            None,
            false,
        );
        assert!(
            st_fake1.mpn.is_empty(),
            "LM393N7 MUST be refused even with from_image:true"
        );

        let p_bss = page_text(
            1,
            "Ordering Information\n\
             Part Number  Package  Packing\n\
             BSS138-7-F   SOT-23   3000 / Tape & Reel\n",
        );
        for fake_bss in ["Diodes BSS138-7-7", "Diodes BSS138-7-F-3000"] {
            let mut st_b = crate::tests::started(fake_bss)?;
            st_b.pages.document = "bss.pdf".into();
            st_b.pages.ordering = 1;
            st_b.asking = Some(scheme_number_decision(&st_b, 1));
            let payload = format!(
                r#"{{"value":"{}","from_image":true,"page":1,"quote":"{}"}}"#,
                crate::part_number(fake_bss),
                crate::part_number(fake_bss)
            );
            let _ = answered_by(&mut st_b, "pub-number", &payload, "agent");
            let view_bss = crate::json(&alloc::collections::BTreeMap::from([(
                "/text",
                p_bss.as_str(),
            )]));
            let _ = replied(
                &mut st_b,
                "pub-verify-scheme",
                "blob:bss".into(),
                &view_bss,
                None,
                false,
            );
            assert!(
                st_b.mpn.is_empty(),
                "{fake_bss} MUST be refused even with from_image:true"
            );
        }

        // Mandatory template character (`A` in `SMBJXXX(C)A-13-F`) enforced even with OCR/from_image!
        let p_smbj_ocr = page_text(
            5,
            "Ordering Information\nSMBJXXX(C)A-13-F \u{FFFD} Tape & Reel\n",
        );
        let mut st_smbj_bad = crate::tests::started("Diodes SMBJ22-13-F")?;
        st_smbj_bad.pages.document = "smbj.pdf".into();
        st_smbj_bad.pages.ordering = 5;
        st_smbj_bad.ordering_scheme_page = 5;
        st_smbj_bad.asking = Some(scheme_number_decision(&st_smbj_bad, 5));
        let _ = answered_by(
            &mut st_smbj_bad,
            "pub-number",
            r#"{"value":"SMBJ22-13-F","from_image":true,"page":5,"quote":"SMBJ22-13-F"}"#,
            "agent",
        );
        let view_smbj = crate::json(&alloc::collections::BTreeMap::from([(
            "/text",
            p_smbj_ocr.as_str(),
        )]));
        let _ = replied(
            &mut st_smbj_bad,
            "pub-verify-scheme",
            "blob:smbj".into(),
            &view_smbj,
            None,
            false,
        );
        assert!(
            st_smbj_bad.mpn.is_empty(),
            "SMBJ22-13-F omitting mandatory 'A' must stay refused even with from_image"
        );

        // Package contradiction on `from_image` segment must still be refused!
        let mut st_pkg_bad = crate::tests::started("APA APA-102-256")?;
        st_pkg_bad.pages.document = "apa102.pdf".into();
        st_pkg_bad.pages.ordering = 2;
        st_pkg_bad.code = "QFN-16".into();
        st_pkg_bad.terminals = 16;
        st_pkg_bad.asking = Some(scheme_number_decision(&st_pkg_bad, 2));
        let _ = answered_by(
            &mut st_pkg_bad,
            "pub-number",
            r#"{"value":"APA-102-256","from_image":true,"page":2,"quote":"APA-102-256 LQFP-64"}"#,
            "agent",
        );
        let _ = replied(
            &mut st_pkg_bad,
            "pub-verify-scheme",
            "blob:0635".into(),
            &view_0635,
            None,
            false,
        );
        assert!(
            st_pkg_bad.mpn.is_empty(),
            "package contradiction on from_image must be refused"
        );

        Ok(())
    }

    #[test]
    fn rc2_must_fix_3a_3b_3c_4a_4b_exact_hayro_reproducers() -> Result<(), String> {
        let run_scheme = |part: &str,
                          ordering_page: u32,
                          doc_text: &str,
                          payload: &str|
         -> Result<(State, Vec<Request>), String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ordering_page;
            st.ordering_scheme_page = ordering_page;
            st.asking = Some(scheme_number_decision(&st, ordering_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc_text)]));
            let reqs = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:rc2".into(),
                &view,
                None,
                false,
            );
            Ok((st, reqs))
        };

        // --- Must-Fix #3a: Multi-placeholder optional trailing suffixes ---
        let ch_ftsh_real =
            template_literal_chunks("FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX").ok_or("chunks ftsh real")?;
        assert!(composed_matches_template_chunks(
            "ftsh-105-01-f-dv-k",
            &ch_ftsh_real
        ));
        assert!(composed_matches_template_chunks(
            "ftsh-105-01-f-dv",
            &ch_ftsh_real
        ));
        assert!(!composed_matches_template_chunks(
            "ftsh-105-01-f-k",
            &ch_ftsh_real
        ));
        assert!(!composed_matches_template_chunks(
            "ftsh-105-01-f-dv-",
            &ch_ftsh_real
        ));

        let ch_ftsh_d = template_literal_chunks("FTSH-1XX-XX-X-D-X-X-X").ok_or("chunks ftsh d")?;
        assert!(composed_matches_template_chunks(
            "ftsh-105-01-f-dv-k",
            &ch_ftsh_d
        ));
        assert!(!composed_matches_template_chunks(
            "ftsh-105-01-f-s-k",
            &ch_ftsh_d
        ));

        let ch_g5q = template_literal_chunks("G5Q-@@@-@-@-@").ok_or("chunks g5q")?;
        assert!(composed_matches_template_chunks("g5q-1 dc5", &ch_g5q));
        assert!(composed_matches_template_chunks(
            "g5q-1a-eu-ha dc12",
            &ch_g5q
        ));
        assert!(!composed_matches_template_chunks("g5v-1 dc5", &ch_g5q));

        let ch_172 = template_literal_chunks("172-EYY-21YRYY1").ok_or("chunks 172")?;
        assert!(composed_matches_template_chunks("172-e25-213r001", &ch_172));
        assert!(!composed_matches_template_chunks(
            "172-e25-993r001",
            &ch_172
        ));
        assert!(!composed_matches_template_chunks(
            "172-e25-213z001",
            &ch_172
        ));

        let ch_smbj = template_literal_chunks("SMBJXXX(C)A-13-F").ok_or("chunks smbj")?;
        assert!(!composed_matches_template_chunks("smbj22-13-f", &ch_smbj));
        assert!(!composed_matches_template_chunks("smbj22c-13-f", &ch_smbj));
        assert!(composed_matches_template_chunks("smbj22a-13-f", &ch_smbj));
        let ch_b2 = template_literal_chunks("B2xxA-13-F").ok_or("chunks b2")?;
        assert!(!composed_matches_template_chunks("b240-13-f", &ch_b2));
        assert!(composed_matches_template_chunks("b240a-13-f", &ch_b2));

        // Exact hayro 1774@r1 Samtec FTSH-105-01-F-DV-K
        let p_1774 = page_text(
            1,
            "FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX\n\
             No OF POSITIONS\n\
             -02 THRU -50\n\
             LEAD STYLE\n\
             -01: .120 [3.05]\n\
             -02: .075 [1.91]\n\
             OPTIONS\n\
             -K: KEYING OPTION FOR MATING WITH FFSD\n\
             -DV: DOUBLE VERTICAL\n\
             PLATING SPECIFICATION\n\
             -F: 3µ\" SELECTIVE GOLD IN CONTACT AREA,\n\
             PACKAGING\n\
             BLANK: TUBES(SEE NOTE 19)\n\
             -TR: TAPE & REEL PACKAGING\n",
        );
        let (st_1774, _) = run_scheme(
            "Samtec FTSH-105-01-F-DV-K",
            1,
            &p_1774,
            r#"{"value":"FTSH-105-01-F-DV-K","segments":[
                {"text":"FTSH-1","quote":"FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX"},
                {"text":"05","quote":"-02 THRU -50"},
                {"text":"-01","quote":"-01: .120 [3.05]"},
                {"text":"-F","quote":"-F: 3µ\" SELECTIVE GOLD IN CONTACT AREA,"},
                {"text":"-DV","quote":"-DV: DOUBLE VERTICAL"},
                {"text":"-K","quote":"-K: KEYING OPTION FOR MATING WITH FFSD"}
            ]}"#,
        )?;
        assert_eq!(st_1774.mpn, "FTSH-105-01-F-DV-K");

        // --- Must-Fix #3b: Exact hayro OMRON 0883@r2 (p. 1) & 1381@orig (p. 1 + p. 2) ---
        let p_0883_exact = page_text(
            1,
            "G5V-1 Low Signal Relay\n\
             ■Model Number Legend\n\
             \n\
             ■Ordering Information\n\
             \n\
             Note: When ordering, add the rated coil voltage to the model number.\n\
             Example: G5V-1 DC3\n\
             \n\
             Classification Enclosure\n\
             rating Contact form Terminal\n\
             Shape Model Rated coil\n\
             voltage\n\
             G5V-1\n\
             3 VDC\n\
             5 VDC\n\
             6 VDC\n\
             12 VDC\n\
             24 VDC\n\
             \n\
             G5V-@-@\n\
             — —\n\
             1 2\n\
             1. Number of Poles/Contact Form\n\
             1: 1-pole/SPDT (1c)\n\
             2. Classification\n\
             None: Standard (Ambient operating temperature 70°C max.)\n\
             T90: Ambient operating temperature 90°C max.\n",
        );
        let (st_0883_ok, _) = run_scheme(
            "OMRON Corporation G5V-1 DC5",
            1,
            &p_0883_exact,
            r#"{"value":"G5V-1 DC5","segments":[
                {"text":"G5V-","quote":"G5V-@-@","page":1},
                {"text":"1","quote":"1: 1-pole/SPDT (1c)","page":1},
                {"text":" ","quote":"Example: G5V-1 DC3","page":1},
                {"text":"DC5","quote":"5 VDC","page":1}
            ]}"#,
        )?;
        assert_eq!(st_0883_ok.mpn, "G5V-1 DC5");
        // Strictly refuse G5V-1 DC7 and G5V-1 AC5 on exact 0883 p. 1
        for (bad_part, bad_val, bad_seg) in [
            ("OMRON Corporation G5V-1 DC7", "G5V-1 DC7", "DC7"),
            ("OMRON Corporation G5V-1 AC5", "G5V-1 AC5", "AC5"),
        ] {
            let payload = format!(
                r#"{{"value":"{bad_val}","segments":[
                    {{"text":"G5V-","quote":"G5V-@-@","page":1}},
                    {{"text":"1","quote":"1: 1-pole/SPDT (1c)","page":1}},
                    {{"text":" ","quote":"Example: G5V-1 DC3","page":1}},
                    {{"text":"{bad_seg}","quote":"5 VDC","page":1}}
                ]}}"#
            );
            let (st_bad, _) = run_scheme(bad_part, 1, &p_0883_exact, &payload)?;
            assert!(st_bad.mpn.is_empty(), "{bad_val} must be refused");
        }

        let p_1381_exact = format!(
            "{}{}",
            page_text(
                1,
                "G5Q PCB Power Relay\n\
                 ■Model Number Legend ■Application Examples\n\
                 RoHS Compliant\n\
                 G5Q-@@@-@-@-@\n\
                 — — — — — —\n\
                 1 2 3 4 5 6\n\
                 1. Number of Poles\n\
                 1 : 1-pole\n\
                 2. Contact Form\n\
                 None : SPDT (1c)\n\
                 A : SPST-NO (1a)\n"
            ),
            page_text(
                2,
                "G5Q PCB Power Relay\n\
                 ■Ordering Information\n\
                 Terminal Shape Market Code Classification Contact Form Enclosure Rating Model Rated Coil Voltage Minimum Packing Unit\n\
                 SPDT(1c)\n\
                 Flux protection\n\
                 G5Q-1\n\
                 5VDC\n\
                 9VDC\n\
                 12VDC\n\
                 24VDC\n\
                 Note 1. When ordering, add the rated coil voltage to the model number.\n\
                 Example: G5Q-1A DC5\n\
                 Rated coil voltage\n"
            )
        );
        // Works whether ordering page is 1 or 2!
        for ord_pg in [1u32, 2u32] {
            let (st_1381_ok, _) = run_scheme(
                "OMRON G5Q-1 DC5",
                ord_pg,
                &p_1381_exact,
                r#"{"value":"G5Q-1 DC5","segments":[
                    {"text":"G5Q-","quote":"G5Q-@@@-@-@-@","page":1},
                    {"text":"1","quote":"1 : 1-pole","page":1},
                    {"text":" ","quote":"Example: G5Q-1A DC5","page":2},
                    {"text":"DC5","quote":"5VDC","page":2}
                ]}"#,
            )?;
            assert_eq!(
                st_1381_ok.mpn, "G5Q-1 DC5",
                "1381 ordering page {ord_pg} must settle"
            );
        }
        let (st_1381_p2_direct, _) = run_scheme(
            "OMRON G5Q-1 DC5",
            2,
            &p_1381_exact,
            r#"{"value":"G5Q-1 DC5","segments":[
                {"text":"G5Q-1","quote":"G5Q-1","page":2},
                {"text":" ","quote":"Example: G5Q-1A DC5","page":2},
                {"text":"DC5","quote":"5VDC","page":2}
            ]}"#,
        )?;
        assert_eq!(st_1381_p2_direct.mpn, "G5Q-1 DC5");

        // --- Must-Fix #3c: Exact hayro GCT Ordering Grid 1857@orig ---
        let p_1857_exact = page_text(
            1,
            "Locating Post\n\
             01 = With\n\
             Packing Options\n\
             A = Tape & Reel (1000 per Reel)\n\
             Switch\n\
             00 = Normally Open\n\
             MEM2075\n\
             Ordering Grid\n\
             00 140 01 A\n\
             Specifications\n\
             Operating Temperature: -25°C to +85°C\n",
        );
        for grid_quote in [
            "00 140 01 A",
            "Ordering Grid\\n00 140 01 A",
            "MEM2075\\nOrdering Grid\\n00 140 01 A",
        ] {
            let payload = format!(
                r#"{{"value":"MEM2075-00-140-01-A","segments":[
                    {{"text":"MEM2075","quote":"MEM2075"}},
                    {{"text":"-"}},
                    {{"text":"00","quote":"00 = Normally Open"}},
                    {{"text":"-"}},
                    {{"text":"140","quote":"{grid_quote}"}},
                    {{"text":"-"}},
                    {{"text":"01","quote":"01 = With"}},
                    {{"text":"-"}},
                    {{"text":"A","quote":"A = Tape & Reel (1000 per Reel)"}}
                ]}}"#
            );
            let (st_1857_ok, _) = run_scheme(
                "GCT (Global Connector Technology) MEM2075-00-140-01-A",
                1,
                &p_1857_exact,
                &payload,
            )?;
            assert_eq!(
                st_1857_ok.mpn, "MEM2075-00-140-01-A",
                "1857 quote {grid_quote} must settle"
            );
        }
        let (st_1857_bad, _) = run_scheme(
            "GCT (Global Connector Technology) MEM2075-00-999-01-A",
            1,
            &p_1857_exact,
            r#"{"value":"MEM2075-00-999-01-A","segments":[
                {"text":"MEM2075","quote":"MEM2075"},
                {"text":"-"},
                {"text":"00","quote":"00 = Normally Open"},
                {"text":"-"},
                {"text":"999","quote":"00 140 01 A"},
                {"text":"-"},
                {"text":"01","quote":"01 = With"},
                {"text":"-"},
                {"text":"A","quote":"A = Tape & Reel (1000 per Reel)"}
            ]}"#,
        )?;
        assert!(
            st_1857_bad.mpn.is_empty(),
            "MEM2075-00-999-01-A must stay refused"
        );

        // --- Must-Fix #4a: Exact hayro 0635@r3 (APA-102-256) sparse artwork page 1 ---
        let p_0635_exact = page_text(
            1,
            "2018/07/20\n\n-256\n\nR:560-1440mcd\nG:450-1125mcd\nB:112.5-450mcd\n",
        );
        let mut st_0635 = crate::tests::started("APA Electronic Co., Ltd. APA-102-256")?;
        st_0635.pages.document = "apa102.pdf".into();
        st_0635.pages.ordering = 1;
        assert_eq!(
            check_early_ordering_admissibility(&st_0635, &p_0635_exact),
            EarlyOrderingCheck::Admissible,
            "0635@r3 sparse artwork p. 1 must defer to part.number"
        );

        // --- Must-Fix #4b: Exact hayro Samtec 2893@r2 (TSW-102-07-G-S) p. 1 + p. 6 ---
        let p_2893_exact = format!(
            "{}{}",
            page_text(
                1,
                "OPTION #1\n\
                 LEAD STYLE\n\
                 -1: -01 THRU -50 (-S, -D, -T)\n\
                 -1=.100[2.54] FILL EVERY POSITION\n\
                 ROW SPECIFICATION (SEE TABLE 2)\n\
                 PLATING SPECIFICATION\n\
                 TSW-XXX-XX-XXX-X-XX-XXX\n\
                 SEE TABLE 1\n\
                 -G: 10µ\" GOLD IN CONTACT AREA, 3µ\" GOLD ON TAIL\n\
                 -S: SINGLE\n\
                 -D: DOUBLE\n\
                 BY:\n\
                 TSW-XXX-XX-XXX-X-XX-XXX\n\
                 DWG. NO.\n"
            ),
            page_text(
                6,
                "THIS DOCUMENT CONTAINS CONFIDENTIAL AND\n\
                 PROPRIETARY INFORMATION AND ALL DESIGN,\n\
                 MANUFACTURING, REPRODUCTION, USE, PATENT RIGHTS\n\
                 AND SALES RIGHTS ARE EXPRESSLY RESERVED BY SAMTEC,\n\
                 INC. THIS DOCUMENT SHALL NOT BE DISCLOSED, IN WHOLE\n\
                 OR PART, TO ANY UNAUTHORIZED PERSON OR ENTITY.\n\
                 * PROPRIETARY NOTE *\n\
                 (1) .230[5.84] POST FOR -RA OR -RE OPTION\n\
                 (2) OMIT WITH -Q ROW SPECIFICATION\n\
                 (7) ON STYLE -08 -LA, RA: \"C\" = .230[5.84]±\n\
                 FIG 6\n\
                 (-26 LEAD STYLE)\n\
                 SHEET SCALE: 3:1\n\
                 PHONE: 812-944-6733 FAX: 812-948-5047\n\
                 TSW-XXX-XX-XXX-X-XX-XXX\n"
            )
        );
        let (st_2893, reqs_2893) = run_scheme(
            "Samtec TSW-102-07-G-S",
            1,
            &p_2893_exact,
            r#"{"value":"TSW-102-07-G-S","segments":[
                {"text":"TSW","quote":"TSW-XXX-XX-XXX-X-XX-XXX","page":1},
                {"text":"-1","quote":"-1=.100[2.54] FILL EVERY POSITION","page":1},
                {"text":"02","quote":"-1: -01 THRU -50 (-S, -D, -T)","page":1},
                {"text":"-07","quote":"LEAD STYLE: SEE TABLE 1","page":6,"from_image":true},
                {"text":"-G","quote":"-G: 10µ\" GOLD IN CONTACT AREA, 3µ\" GOLD ON TAIL","page":1},
                {"text":"-S","quote":"-S: SINGLE","page":1}
            ]}"#,
        )?;
        assert_eq!(st_2893.mpn, "TSW-102-07-G-S");
        assert!(
            st_2893
                .review_notes
                .iter()
                .any(|n| n.code == "part.number.page_image")
        );
        let rec_2893 = reqs_2893
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for 2893")?;
        assert_eq!(rec_2893.status, Status::Unverified);
        let ans_2893 = rec_2893.answer.as_ref().ok_or("missing 2893 answer")?;
        assert_eq!(ans_2893.by, "page_image");
        assert_eq!(ans_2893.confidence, Confidence::Low);
        assert!(ans_2893.verified.iter().all(|v| !v.ok));

        // Strict security control: cross-page `from_image` on B228A-13-F (p. 1 scheme + p. 2 sibling table) MUST stay refused!
        let p_b228 = format!(
            "{}{}",
            page_text(
                1,
                "B220/A - B260/A\n\
                 Ordering Information (Note 4)\n\
                 Part Number* Qualification Case Packaging\n\
                 B2xxA-13-F Standard SMA 5,000/Tape & Reel\n\
                 B2xx-13-F Standard SMB 3,000/Tape & Reel\n\
                 * x = Device type, e.g. B260A-13-F (SMA package); B240-13-F (SMB package).\n"
            ),
            page_text(
                2,
                "B220/A - B260/A\n\
                 Maximum Ratings (@TA = +25°C, unless otherwise specified.)\n\
                 Characteristic Symbol B220/A B230/A B240/A B250/A B260/A Unit\n\
                 Peak Repetitive Reverse Voltage VRRM 20 30 40 50 60 V\n\
                 RMS Reverse Voltage VR(RMS) 14 21 28 35 42 V\n\
                 Average Rectified Output Current IO 2.0 A\n\
                 Electrical Characteristics (@TA = +25°C, unless otherwise specified.)\n\
                 Forward Voltage Drop B220/A, B230/A, B240/A, B250/A, B260/A VF 0.50 0.70 V\n"
            )
        );
        let (st_b228_bad, _) = run_scheme(
            "Diodes Incorporated B228A-13-F",
            1,
            &p_b228,
            r#"{"value":"B228A-13-F","segments":[
                {"text":"B2","quote":"B2xxA-13-F","page":1},
                {"text":"28","quote":"28","page":2,"from_image":true},
                {"text":"A-13-F","quote":"B2xxA-13-F","page":1}
            ]}"#,
        )?;
        assert!(
            st_b228_bad.mpn.is_empty(),
            "B228A-13-F cross-page from_image MUST stay refused"
        );

        Ok(())
    }

    #[test]
    fn h2_h3_h4_h5_exact_reproducers_and_strict_negative_controls() -> Result<(), String> {
        let run_scheme_with = |part: &str,
                               ordering_page: u32,
                               code: &str,
                               terminals: u32,
                               doc_text: &str,
                               payload: &str|
         -> Result<(State, Vec<Request>), String> {
            let mut st = crate::tests::started(part)?;
            st.pages.document = "ds.pdf".into();
            st.pages.ordering = ordering_page;
            st.ordering_scheme_page = ordering_page;
            if !code.is_empty() {
                st.code = code.into();
            }
            if terminals > 0 {
                st.terminals = terminals;
            }
            st.asking = Some(scheme_number_decision(&st, ordering_page));
            let _ = answered_by(&mut st, "pub-number", payload, "agent");
            let view = crate::json(&alloc::collections::BTreeMap::from([("/text", doc_text)]));
            let reqs = replied(
                &mut st,
                "pub-verify-scheme",
                "blob:h".into(),
                &view,
                None,
                false,
            );
            Ok((st, reqs))
        };

        // =========================================================================
        // H2: Order code split between artwork (`APA-102`) and text (`-256`) on p. 1
        // Reproducer: 0635@r4 APA Electronic Co., Ltd. APA-102-256
        // =========================================================================
        let p_0635 = page_text(
            1,
            "2018/07/20\n\n-256\n\nR:560-1440mcd\nG:450-1125mcd\nB:112.5-450mcd\n",
        );
        for payload in [
            r#"{"value":"APA-102-256","scheme":{"segments":[{"text":"APA-102","quote":"SUPER LED APA-102","page":1,"from_image":true},{"text":"-256","quote":"-256","page":1}]}}"#,
            r#"{"value":"APA-102-256","scheme":{"segments":[{"text":"APA-102","quote":"PRODUCT SPECIFICATIONS\nModel number\nSUPER LED\nAPA-102","page":1,"from_image":true},{"text":"-256","quote":"-256","page":1}]}}"#,
        ] {
            let (st, reqs) = run_scheme_with(
                "APA Electronic Co., Ltd. APA-102-256",
                1,
                "",
                7,
                &p_0635,
                payload,
            )?;
            assert_eq!(st.mpn, "APA-102-256", "H2 split artwork+text must succeed");
            assert!(
                st.review_notes
                    .iter()
                    .any(|n| n.code == "part.number.page_image"),
                "H2 must record part.number.page_image review note"
            );
            let rec = reqs
                .iter()
                .find_map(|r| match r {
                    Request::Record { decisions } => decisions.first(),
                    _ => None,
                })
                .ok_or("expected recorded decision for H2")?;
            assert_eq!(rec.status, Status::Unverified);
            let ans = rec.answer.as_ref().ok_or("missing H2 answer")?;
            assert_eq!(ans.by, "page_image");
            assert_eq!(ans.confidence, Confidence::Low);
            assert!(ans.verified.iter().all(|v| !v.ok), "H2 must have ok: false");
        }
        // H2 negative controls:
        // 1. Unprinted text suffix `-999` must stay refused.
        let (st_h2_fake_suf, _) = run_scheme_with(
            "APA Electronic Co., Ltd. APA-102-999",
            1,
            "",
            7,
            &p_0635,
            r#"{"value":"APA-102-999","scheme":{"segments":[{"text":"APA-102","quote":"SUPER LED APA-102","page":1,"from_image":true},{"text":"-999","quote":"-999","page":1}]}}"#,
        )?;
        assert!(
            st_h2_fake_suf.mpn.is_empty(),
            "H2 unprinted text piece -999 MUST stay refused"
        );
        // 2. Without `from_image: true`, cannot settle from a sparse non-scheme page.
        let (st_h2_no_img, _) = run_scheme_with(
            "APA Electronic Co., Ltd. APA-102-256",
            1,
            "",
            7,
            &p_0635,
            r#"{"value":"APA-102-256","scheme":{"segments":[{"text":"APA-102","quote":"-256","page":1},{"text":"-256","quote":"-256","page":1}]}}"#,
        )?;
        assert!(
            st_h2_no_img.mpn.is_empty(),
            "H2 without from_image MUST stay refused"
        );
        // 3. Complete text order-code table (LM393N7) cannot abuse split artwork+text!
        let p_lm393 = page_text(
            1,
            "Ordering Information\n\
             Part Number  Package  Shipping\n\
             LM393NG      PDIP-8   50 / Rail\n\
             LM393DR      SOIC-8   2500 / Reel\n\
             Page 7\n",
        );
        let (st_h2_lm393, _) = run_scheme_with(
            "onsemi LM393N7",
            1,
            "PDIP-8",
            8,
            &p_lm393,
            r#"{"value":"LM393N7","scheme":{"segments":[{"text":"LM393N","quote":"LM393N","page":1,"from_image":true},{"text":"7","quote":"7","page":1}]}}"#,
        )?;
        assert!(
            st_h2_lm393.mpn.is_empty(),
            "LM393N7 split artwork+text MUST stay refused"
        );
        // 4. Package contradiction on H2 visual quote MUST stay refused.
        let (st_h2_pkg_bad, _) = run_scheme_with(
            "APA Electronic Co., Ltd. APA-102-256",
            1,
            "QFN-16",
            16,
            &p_0635,
            r#"{"value":"APA-102-256","scheme":{"segments":[{"text":"APA-102","quote":"APA-102 LQFP-64","page":1,"from_image":true},{"text":"-256","quote":"-256","page":1}]}}"#,
        )?;
        assert!(
            st_h2_pkg_bad.mpn.is_empty(),
            "H2 package contradiction MUST stay refused"
        );

        // =========================================================================
        // H3: Seven-segment Samtec ordering scheme on dense page 1
        // Reproducer: 1640@r3 Samtec FTSH-107-01-L-DV-K-A
        // =========================================================================
        let p_1640 = page_text(
            1,
            "THIS DOCUMENT CONTAINS CONFIDENTIAL AND\n\
             PROPRIETARY INFORMATION AND ALL DESIGN,\n\
             MANUFACTURING, REPRODUCTION, USE, PATENT RIGHTS\n\
             AND SALES RIGHTS ARE EXPRESSLY RESERVED BY SAMTEC,\n\
             INC. THIS DOCUMENT SHALL NOT BE DISCLOSED, IN WHOLE\n\
             OR PART, TO ANY UNAUTHORIZED PERSON OR ENTITY NOR\n\
             REPRODUCED, TRANSFERRED OR INCORPORATED IN ANY\n\
             OTHER PROJECT IN ANY MANNER WITHOUT THE EXPRESS\n\
             WRITTEN CONSENT OF SAMTEC, INC.\n\
             * PROPRIETARY NOTE *\n\
             DO NOT SCALE FROM THIS PRINT\n\
             FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX\n\
             No OF POSITIONS\n\
             -02 THRU -50\n\
              (PER ROW)\n\
             LEAD STYLE\n\
             -01: .120 [3.05]\n\
             -02: .075 [1.91]\n\
             -03: .065 [1.65]\n\
             -04: .150 [3.81]\n\
             -05 .170 [4.32]\n\
             -14: .150 [3.81]\n\
             OPTIONS\n\
             -ES: END SHROUDS (SEE FIG 6, SHT 3)\n\
             -EJ: EJECTOR SHROUDS: SEE FIG 4, SHT 2)\n\
             -EJM: EJECTOR SHROUDS WITH MOLDED ALIGNMENT PIN\n\
             -EJC: EJECTOR SHROUDS WITH LOCKING CLIP\n\
             -EC: LOCKING CLIP (SEE FIG 7, SHT 3 & NOTE 11)\n\
             -EP: GUIDE POST (SEE FIG 8, SHT 3; 9 POS MIN; -02 & -03 LEAD STYLE\n\
             -EL: BOARD LOCK (SEE FIG 9, SHT 3)\n\
             -EPC: GUIDE POST & LOCKING CLIP\n\
             -A: ALIGNMENT PIN (MOLDED OR STAKED; SEE FIG 3, SHT 2)\n\
               (MOLDED: 3 POS MIN; STAKED: 6 POS MIN)\n\
               (SAMTEC DISCRETION ON WHICH -A PIN USED)\n\
             -K: KEYING OPTION FOR MATING WITH FFSD\n\
               (SEE TABLE 3, SHT 2; 05 THRU 25 AVAILABLE AS STANDARD)\n\
               (ALIGNMENT PIN AVAILABLE WITH -K OPTION BUT MUST BE MOLDED)\n\
               (MUST USE FTSH-50-CN-XX-X OR FTSHC-50-CN-XX-X)\n\
             -DV: DOUBLE VERTICAL\n\
             PLATING SPECIFICATION\n\
             -L: 10µ\" SELECTIVE GOLD IN CONTACT AREA,\n\
               MATTE TIN ON TAIL\n\
             -F: 3µ\" SELECTIVE GOLD IN CONTACT AREA,\n\
               MATTE TIN ON TAIL\n\
             -S: 30µ\" SELECTIVE GOLD IN CONTACT AREA,\n\
               MATTE TIN ON TAIL\n\
             -H: 30µ\" GOLD IN CONTACT AREA,\n\
               3µ\" GOLD ON TAIL\n\
             PACKAGING\n\
             BLANK: TUBES(SEE NOTE 19)\n\
             -TR: TAPE & REEL PACKAGING (SEE NOTES 20 & 21)\n\
             -FR: FULL REEL QTY. TAPE AND REEL (SEE NOTES 20 & 21)\n\
             PICK & PLACE OPTION\n\
               -P: PICK & PLACE PAD (4 POS MIN)\n\
             *-M: METAL PICK & PLACE PAD (5 POS MIN; USE MPP-22-5)\n\
             FTSH-50-D\n\
             FIG 1\n\
             FTSH-1XX-XX-XXX-DV SHOWN\n\
             BY: FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX DWG. NO.\n\
             NOTES:\n\
               1. REPRESENTS A CRITICAL DIMENSION.\n\
               2. PARTS MAY BE CUT TO POSITION.\n\
               3. MAXIMUM CUT FLASH: .020[0.51], LOOSE FLASH MUST BE REMOVED.\n\
              19. TUBES ARE STANDARD PACKAGING FOR 4-50 POS.\n\
             PHONE: 812-944-6733 FAX: 812-948-5047\n\
             REVISION FZ\n",
        );
        for payload in [
            r#"{"value":"FTSH-107-01-L-DV-K-A","scheme":{"segments":[
                {"text":"FTSH-1","quote":"FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX"},
                {"text":"07","quote":"-02 THRU -50"},
                {"text":"-01","quote":"-01: .120 [3.05]"},
                {"text":"-L","quote":"-L: 10µ\" SELECTIVE GOLD"},
                {"text":"-DV","quote":"-DV: DOUBLE VERTICAL"},
                {"text":"-K","quote":"-K: KEYING OPTION"},
                {"text":"-A","quote":"-A: ALIGNMENT PIN"}
            ]}}"#,
            r#"{"value":"FTSH-107-01-L-DV-K-A","scheme":{"segments":[
                {"text":"FTSH-1","quote":"FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX"},
                {"text":"07","quote":"-02 THRU -50"},
                {"text":"-01","quote":"-01: .120 [3.05]"},
                {"text":"-L","quote":"-L: 10µ\" SELECTIVE GOLD IN CONTACT AREA,"},
                {"text":"-DV","quote":"-DV: DOUBLE VERTICAL"},
                {"text":"-K","quote":"-K: KEYING OPTION FOR MATING WITH FFSD"},
                {"text":"-A","quote":"-A: ALIGNMENT PIN (MOLDED OR STAKED; SEE FIG 3, SHT 2)"}
            ]}}"#,
        ] {
            let (st, reqs) =
                run_scheme_with("Samtec FTSH-107-01-L-DV-K-A", 1, "", 14, &p_1640, payload)?;
            assert_eq!(
                st.mpn, "FTSH-107-01-L-DV-K-A",
                "H3 7-segment Samtec code must settle"
            );
            let rec = reqs
                .iter()
                .find_map(|r| match r {
                    Request::Record { decisions } => decisions.first(),
                    _ => None,
                })
                .ok_or("expected recorded decision for H3")?;
            assert_eq!(rec.status, Status::Settled);
            let ans = rec.answer.as_ref().ok_or("missing H3 answer")?;
            assert_eq!(ans.by, "composed_from_scheme");
            assert_eq!(ans.confidence, Confidence::High);
            assert!(ans.verified.iter().all(|v| v.ok));
        }
        // H3 negative controls:
        // 1. Out-of-range position `99` outside `-02 THRU -50` MUST stay refused.
        let (st_h3_bad_pos, _) = run_scheme_with(
            "Samtec FTSH-199-01-L-DV-K-A",
            1,
            "",
            14,
            &p_1640,
            r#"{"value":"FTSH-199-01-L-DV-K-A","scheme":{"segments":[
                {"text":"FTSH-1","quote":"FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX"},
                {"text":"99","quote":"-02 THRU -50"},
                {"text":"-01","quote":"-01: .120 [3.05]"},
                {"text":"-L","quote":"-L: 10µ\" SELECTIVE GOLD"},
                {"text":"-DV","quote":"-DV: DOUBLE VERTICAL"},
                {"text":"-K","quote":"-K: KEYING OPTION"},
                {"text":"-A","quote":"-A: ALIGNMENT PIN"}
            ]}}"#,
        )?;
        assert!(
            st_h3_bad_pos.mpn.is_empty(),
            "H3 out-of-range position 99 MUST stay refused"
        );
        // 2. Omitting mandatory `-DV` fixed literal chunk MUST stay refused.
        let (st_h3_no_dv, _) = run_scheme_with(
            "Samtec FTSH-107-01-L-K-A",
            1,
            "",
            14,
            &p_1640,
            r#"{"value":"FTSH-107-01-L-K-A","scheme":{"segments":[
                {"text":"FTSH-1","quote":"FTSH-1XX-XX-XXX-DV-XXX-XXX-X-XX"},
                {"text":"07","quote":"-02 THRU -50"},
                {"text":"-01","quote":"-01: .120 [3.05]"},
                {"text":"-L","quote":"-L: 10µ\" SELECTIVE GOLD"},
                {"text":"-K","quote":"-K: KEYING OPTION"},
                {"text":"-A","quote":"-A: ALIGNMENT PIN"}
            ]}}"#,
        )?;
        assert!(
            st_h3_no_dv.mpn.is_empty(),
            "H3 omitting mandatory -DV MUST stay refused"
        );

        // =========================================================================
        // H4: Per-quote `from_image` on mixed text+artwork scheme page
        // Reproducer: 1827@r2 Taitien XYDBPCNANF-12.000000
        // =========================================================================
        let p_1827 = page_text(
            1,
            "XO-0131\n\
             Rev(58) 09/2026\n\
             www.taitien.com\n\
             sales@taitien.com.tw 173\n\
             Model Numbering Guide – Crystal Units\n\
             Available options\n\
             Requirement\n\
             Oscillator\n\
             A: AT\n\
             T:AT 3rd\n\
             Overtone\n\
             X: X’tal  A:± 5 A: ± 5 A:For O:Laser Seal F: RoHs\n\
             B: ±10\n\
             ± 15\n\
             C: ± 20\n\
             ± 25\n\
             ± 30\n\
             (MHz\n\
             series)\n\
             9\n\
             10\n\
             Automotive\n\
             B:Spurious\n\
             D: DLD\n\
             N: No Special\n\
             N :Normal\n\
             Compliant\n\
             Y:Channel ID\n\
             ± 40\n\
             G: ± 50\n\
             ± 100\n\
              18\n\
             20\n\
             25\n\
             E:± 30\n\
             F:± 40\n\
             G:± 50\n\
             P: Pullability\n\
             S: Several\n\
              J :32\n\
              K :50\n\
             N:No Standard I:± 150\n\
              S :Series\n\
             J:-40~+105\n\
              Normal\n\
             (XA3.0x8.0size\n\
             J: XB1.0x4.0size\n\
             P:XD 1.6x1.0size\n\
             M:XD2.0x1.2size\n\
             RoHS\n\
             Compliant\n\
             B: Non-RoHS\n\
             Compliant\n\
             Y:Channel ID\n\
             X Y C D D L N A N F\n\
             *Not all combinations of options are available.\n\
             Example: XYCDDLNANF-40.000000\n\
             Type X’tal\n\
             Package 2.5 x 2.0 mm\n\
             Frequency 40.000000 MHz\n",
        );
        let payload_1827_ok = r#"{"value":"XYDBPCNANF-12.000000","scheme":{"segments":[
            {"text":"X","quote":"X: X’tal"},
            {"text":"Y","quote":"Y: 2.5x2.0","from_image":true},
            {"text":"D","quote":"D: 12","from_image":true},
            {"text":"B","quote":"B:±10","from_image":true},
            {"text":"P","quote":"P: ±15","from_image":true},
            {"text":"C","quote":"C:-20~+70","from_image":true},
            {"text":"N","quote":"N: No Special"},
            {"text":"A","quote":"A: AT"},
            {"text":"N","quote":"N :Normal"},
            {"text":"F","quote":"F: RoHs"},
            {"text":"-","quote":"XYCDDLNANF-40.000000"},
            {"text":"12.000000","quote":"XX.XXXXXX","from_image":true}
        ]}}"#;
        let (st_1827, reqs_1827) = run_scheme_with(
            "Taitien XYDBPCNANF-12.000000",
            1,
            "",
            4,
            &p_1827,
            payload_1827_ok,
        )?;
        assert_eq!(
            st_1827.mpn, "XYDBPCNANF-12.000000",
            "H4 Taitien mixed text+artwork must settle as Unverified (note: {})",
            st_1827.note
        );
        assert!(
            st_1827
                .review_notes
                .iter()
                .any(|n| n.code == "part.number.page_image"),
            "H4 must record part.number.page_image flag"
        );
        let rec_1827 = reqs_1827
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for H4")?;
        assert_eq!(rec_1827.status, Status::Unverified);
        assert!(
            rec_1827.check().is_ok(),
            "H4 12-segment decision must satisfy ABI limits (<= {} evidence): {:?}",
            crate::limits::EVIDENCE,
            rec_1827.check()
        );
        let cand_1827 = rec_1827
            .candidates
            .iter()
            .find(|c| c.value == "XYDBPCNANF-12.000000")
            .ok_or("missing H4 candidate")?;
        assert!(
            !cand_1827.evidence.is_empty() && cand_1827.evidence.len() <= crate::limits::EVIDENCE,
            "H4 12-segment evidence must be compacted to 1..={} entries, got {}: {:?}",
            crate::limits::EVIDENCE,
            cand_1827.evidence.len(),
            cand_1827.evidence
        );
        let ans_1827 = rec_1827.answer.as_ref().ok_or("missing H4 answer")?;
        assert_eq!(ans_1827.by, "page_image");
        assert_eq!(ans_1827.confidence, Confidence::Low);
        assert!(
            ans_1827.verified.iter().all(|v| !v.ok),
            "H4 must have ok: false"
        );

        // H4 negative controls:
        // 1. Same missing quotes WITHOUT `from_image: true` MUST stay refused.
        let (st_1827_no_img, _) = run_scheme_with(
            "Taitien XYDBPCNANF-12.000000",
            1,
            "",
            4,
            &p_1827,
            r#"{"value":"XYDBPCNANF-12.000000","scheme":{"segments":[
                {"text":"X","quote":"X: X’tal"},
                {"text":"Y","quote":"Y: 2.5x2.0"},
                {"text":"D","quote":"D: 12"},
                {"text":"B","quote":"B:±10"},
                {"text":"P","quote":"P: ±15"},
                {"text":"C","quote":"C:-20~+70"},
                {"text":"N","quote":"N: No Special"},
                {"text":"A","quote":"A: AT"},
                {"text":"N","quote":"N :Normal"},
                {"text":"F","quote":"F: RoHs"},
                {"text":"-","quote":"XYCDDLNANF-40.000000"},
                {"text":"12.000000","quote":"XX.XXXXXX"}
            ]}}"#,
        )?;
        assert!(
            st_1827_no_img.mpn.is_empty(),
            "H4 without from_image MUST stay refused"
        );
        // 2. Marking a quote already printed in the text layer (`X: X’tal`) as `from_image: true` MUST be refused.
        let (st_1827_text_as_img, _) = run_scheme_with(
            "Taitien XYDBPCNANF-12.000000",
            1,
            "",
            4,
            &p_1827,
            r#"{"value":"XYDBPCNANF-12.000000","scheme":{"segments":[
                {"text":"X","quote":"X: X’tal","from_image":true},
                {"text":"Y","quote":"Y: 2.5x2.0","from_image":true},
                {"text":"D","quote":"D: 12","from_image":true},
                {"text":"B","quote":"B:±10","from_image":true},
                {"text":"P","quote":"P: ±15","from_image":true},
                {"text":"C","quote":"C:-20~+70","from_image":true},
                {"text":"N","quote":"N: No Special"},
                {"text":"A","quote":"A: AT"},
                {"text":"N","quote":"N :Normal"},
                {"text":"F","quote":"F: RoHs"},
                {"text":"-","quote":"XYCDDLNANF-40.000000"},
                {"text":"12.000000","quote":"XX.XXXXXX","from_image":true}
            ]}}"#,
        )?;
        assert!(
            st_1827_text_as_img.mpn.is_empty(),
            "H4 from_image on a quote already in text layer MUST stay refused"
        );
        // 3. Bare ungrounded visual quote (`quote: "Y"`) on searchable scheme page MUST be refused.
        let (st_1827_bare_q, _) = run_scheme_with(
            "Taitien XYDBPCNANF-12.000000",
            1,
            "",
            4,
            &p_1827,
            r#"{"value":"XYDBPCNANF-12.000000","scheme":{"segments":[
                {"text":"X","quote":"X: X’tal"},
                {"text":"Y","quote":"Y","from_image":true},
                {"text":"D","quote":"D: 12","from_image":true},
                {"text":"B","quote":"B:±10","from_image":true},
                {"text":"P","quote":"P: ±15","from_image":true},
                {"text":"C","quote":"C:-20~+70","from_image":true},
                {"text":"N","quote":"N: No Special"},
                {"text":"A","quote":"A: AT"},
                {"text":"N","quote":"N :Normal"},
                {"text":"F","quote":"F: RoHs"},
                {"text":"-","quote":"XYCDDLNANF-40.000000"},
                {"text":"12.000000","quote":"XX.XXXXXX","from_image":true}
            ]}}"#,
        )?;
        assert!(
            st_1827_bare_q.mpn.is_empty(),
            "H4 bare visual quote MUST stay refused"
        );
        // 4. All segments marked `from_image: true` (0 text-verified segments) MUST stay refused.
        let (st_1827_all_img, _) = run_scheme_with(
            "Taitien XYDBPCNANF-12.000000",
            1,
            "",
            4,
            &p_1827,
            r#"{"value":"XYDBPCNANF-12.000000","scheme":{"segments":[
                {"text":"XYDBPCNANF","quote":"XYDBPCNANF: crystal","from_image":true},
                {"text":"-","from_image":true},
                {"text":"12.000000","quote":"XX.XXXXXX","from_image":true}
            ]}}"#,
        )?;
        assert!(
            st_1827_all_img.mpn.is_empty(),
            "H4 all-from_image without text anchor MUST stay refused"
        );
        // 5. Same-page `from_image: true` on B228A-13-F (competing siblings B220/A..B260/A) MUST stay refused!
        let p_b228_p1 = page_text(
            1,
            "B220/A - B260/A\n\
             Ordering Information (Note 4)\n\
             Part Number* Qualification Case Packaging\n\
             B2xxA-13-F Standard SMA 5,000/Tape & Reel\n\
             B2xx-13-F Standard SMB 3,000/Tape & Reel\n\
             * x = Device type, e.g. B260A-13-F (SMA package); B240-13-F (SMB package).\n",
        );
        let (st_b228_p1_img, _) = run_scheme_with(
            "Diodes Incorporated B228A-13-F",
            1,
            "SMA",
            2,
            &p_b228_p1,
            r#"{"value":"B228A-13-F","scheme":{"segments":[
                {"text":"B2","quote":"B2xxA-13-F","page":1},
                {"text":"28","quote":"28: 28V","page":1,"from_image":true},
                {"text":"A-13-F","quote":"B2xxA-13-F","page":1}
            ]}}"#,
        )?;
        assert!(
            st_b228_p1_img.mpn.is_empty(),
            "B228A-13-F same-page from_image with competing siblings MUST stay refused"
        );
        // 6. Fake `SMBJ800CA` via `from_image: true` on SMBJ scheme with sibling list MUST stay refused!
        let p_smbj = page_text(
            1,
            "SMBJ5.0A - SMBJ170CA\n\
             Ordering Information\n\
             SMBJXXX(C)A-13-F Standard SMB 3,000/Tape & Reel\n\
             SMBJ5.0A  5.0V\n\
             SMBJ170CA 170V\n",
        );
        let (st_smbj800, _) = run_scheme_with(
            "Diodes SMBJ800CA",
            1,
            "SMB",
            2,
            &p_smbj,
            r#"{"value":"SMBJ800CA","scheme":{"segments":[
                {"text":"SMBJ","quote":"SMBJXXX(C)A-13-F","page":1},
                {"text":"800","quote":"800: 800V","page":1,"from_image":true},
                {"text":"CA","quote":"SMBJXXX(C)A-13-F","page":1}
            ]}}"#,
        )?;
        assert!(
            st_smbj800.mpn.is_empty(),
            "SMBJ800CA via from_image MUST stay refused"
        );

        // =========================================================================
        // H5: Base code + taping code in two cells of one horizontal table row
        // Reproducer: 2507@r2 ROHM DTC123JKA + T146 -> DTC123JKAT146
        // =========================================================================
        let p_2507 = page_text(
            1,
            "DTC123J series\n\
             NPN 100mA 50V Digital Transistor (Bias Resistor Built-in Transistor) Datasheet\n\
             lPackaging specifications\n\
             \n\
             Part No. Package Package\n\
             size\n\
             Taping\n\
             code\n\
             Reel size\n\
             (mm)\n\
             Tape width\n\
             (mm)\n\
             Quantity\n\
             (pcs) Marking\n\
             DTC123JM SOT-723 1212 T2L 180 8 8000 E42\n\
             DTC123JEB SOT-416FL 1616 TL 180 8 3000 E42\n\
             DTC123JE3 SOT-416 1616 TL 180 8 3000 E42\n\
             DTC123JUB SOT-323FL 2021 TL 180 8 3000 142\n\
             DTC123JU3 SOT-323 2021 T106 180 8 3000 142\n\
             DTC123JKA SOT-346 2928 T146 180 8 3000 E42\n\
             \n\
             www.rohm.com\n\
             © 2024 ROHM Co., Ltd. All rights reserved. 1/10 20240913 - Rev.006\n",
        );
        // Positive 1: exact 13a.json single-row quote
        // Positive 2: exact 14a.json header + rows table quote
        for payload in [
            r#"{"value":"DTC123JKAT146","scheme":{"segments":[
                {"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"},
                {"text":"T146","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"}
            ]}}"#,
            r#"{"value":"DTC123JKAT146","scheme":{"segments":[
                {"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"},
                {"text":"T146","quote":"Part No. Package Package\nsize\nTaping\ncode\nReel size\n(mm)\nTape width\n(mm)\nQuantity\n(pcs) Marking\nDTC123JM SOT-723 1212 T2L 180 8 8000 E42\nDTC123JEB SOT-416FL 1616 TL 180 8 3000 E42\nDTC123JE3 SOT-416 1616 TL 180 8 3000 E42\nDTC123JUB SOT-323FL 2021 TL 180 8 3000 142\nDTC123JU3 SOT-323 2021 T106 180 8 3000 142\nDTC123JKA SOT-346 2928 T146 180 8 3000 E42"}
            ]}}"#,
        ] {
            let (st, reqs) = run_scheme_with("ROHM DTC123JKAT146", 1, "", 3, &p_2507, payload)?;
            assert_eq!(
                st.mpn, "DTC123JKAT146",
                "H5 ROHM base + taping code must settle"
            );
            let rec = reqs
                .iter()
                .find_map(|r| match r {
                    Request::Record { decisions } => decisions.first(),
                    _ => None,
                })
                .ok_or("expected recorded decision for H5")?;
            assert_eq!(rec.status, Status::Settled);
            let ans = rec.answer.as_ref().ok_or("missing H5 answer")?;
            assert_eq!(ans.by, "composed_from_scheme");
            assert_eq!(ans.confidence, Confidence::High);
            assert!(ans.verified.iter().all(|v| v.ok));
        }

        // H5 strict negative controls:
        // 1. Shortened quote `"T146 180 8 3000 E42"` MUST NOT pass by misreading marking `E42` as meaning!
        let (st_h5_short, _) = run_scheme_with(
            "ROHM DTC123JKAT146",
            1,
            "",
            3,
            &p_2507,
            r#"{"value":"DTC123JKAT146","scheme":{"segments":[
                {"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"},
                {"text":"T146","quote":"T146 180 8 3000 E42"}
            ]}}"#,
        )?;
        assert!(
            st_h5_short.mpn.is_empty(),
            "H5 shortened quote misreading marking E42 as taping meaning MUST be refused"
        );
        // 2. Appending Marking cell `E42` as suffix (`DTC123JKAE42`) MUST be refused!
        let (st_h5_marking, _) = run_scheme_with(
            "ROHM DTC123JKAE42",
            1,
            "",
            3,
            &p_2507,
            r#"{"value":"DTC123JKAE42","scheme":{"segments":[
                {"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"},
                {"text":"E42","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"}
            ]}}"#,
        )?;
        assert!(
            st_h5_marking.mpn.is_empty(),
            "H5 Marking cell E42 as suffix MUST be refused"
        );
        // 3. Cross-row taping code borrowing (`DTC123JKAT2L` using `DTC123JM`'s `T2L`) MUST be refused!
        for cross_quote in [
            "DTC123JM SOT-723 1212 T2L 180 8 8000 E42",
            "T2L 180 8 8000 E42",
        ] {
            let payload = format!(
                r#"{{"value":"DTC123JKAT2L","scheme":{{"segments":[
                    {{"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"}},
                    {{"text":"T2L","quote":"{cross_quote}"}}
                ]}}}}"#
            );
            let (st_h5_cross, _) =
                run_scheme_with("ROHM DTC123JKAT2L", 1, "", 3, &p_2507, &payload)?;
            assert!(
                st_h5_cross.mpn.is_empty(),
                "H5 cross-row taping code T2L on DTC123JKA (quote `{cross_quote}`) MUST be refused"
            );
        }
        // 4. Bogus suffix (`T999`) or numeric column (`180`, `3000`) MUST be refused!
        for (bad_code, bad_seg, bad_q) in [
            (
                "ROHM DTC123JKAT999",
                "T999",
                "DTC123JKA SOT-346 2928 T146 180 8 3000 E42",
            ),
            (
                "ROHM DTC123JKA180",
                "180",
                "DTC123JKA SOT-346 2928 T146 180 8 3000 E42",
            ),
            (
                "ROHM DTC123JKA3000",
                "3000",
                "DTC123JKA SOT-346 2928 T146 180 8 3000 E42",
            ),
        ] {
            let val = crate::part_number(bad_code);
            let payload = format!(
                r#"{{"value":"{val}","scheme":{{"segments":[
                    {{"text":"DTC123JKA","quote":"DTC123JKA SOT-346 2928 T146 180 8 3000 E42"}},
                    {{"text":"{bad_seg}","quote":"{bad_q}"}}
                ]}}}}"#
            );
            let (st_bad, _) = run_scheme_with(bad_code, 1, "", 3, &p_2507, &payload)?;
            assert!(
                st_bad.mpn.is_empty(),
                "H5 bogus suffix {val} MUST be refused"
            );
        }
        // 5. Package contradiction on a horizontal taping table row MUST still be refused!
        let p_rohm_pkg = page_text(
            1,
            "Packaging specifications\n\
             Part No. Package Taping code Reel size (mm) Quantity (pcs) Marking\n\
             DTC123JKA SOT-23 T146 180 3000 E42\n",
        );
        let (st_h5_pkg_bad, _) = run_scheme_with(
            "ROHM DTC123JKAT146",
            1,
            "QFN-16",
            16,
            &p_rohm_pkg,
            r#"{"value":"DTC123JKAT146","scheme":{"segments":[
                {"text":"DTC123JKA","quote":"DTC123JKA SOT-23 T146 180 3000 E42"},
                {"text":"T146","quote":"DTC123JKA SOT-23 T146 180 3000 E42"}
            ]}}"#,
        )?;
        assert!(
            st_h5_pkg_bad.mpn.is_empty(),
            "H5 package contradiction MUST be refused"
        );

        // =========================================================================
        // v0.3.8-rc2 Blocker #1 & #2 regressions:
        // 1. `compact_scheme_evidence` never exceeds ABI `limits::EVIDENCE` (8),
        //    even across > 8 distinct pages.
        // 2. `2893@r2` fake `-Z` (`from_image: true` on text-bearing p. 1) MUST be
        //    refused, while real `-07` on artwork Table 1 (p. 6) still PASSES as
        //    Unverified / Low / page_image / ok: false.
        // 3. `1857@orig` fake `999` (`from_image: true` on text-bearing Ordering
        //    Grid p. 1) MUST be refused, while real `140` still PASSES as Settled.
        // =========================================================================
        let multi_page_ev: Vec<Evidence> = (1..=12u32)
            .map(|pg| Evidence {
                source: Source::Document,
                reference: "doc.pdf".into(),
                page: pg,
                location: format!("ordering scheme segment \"S{pg}\""),
                quote: format!("S{pg}: option {pg}"),
            })
            .collect();
        let compacted = compact_scheme_evidence(multi_page_ev, crate::limits::EVIDENCE);
        assert_eq!(
            compacted.len(),
            crate::limits::EVIDENCE,
            "multi-page evidence > 8 must fold cleanly to exactly {}",
            crate::limits::EVIDENCE
        );
        assert!(
            compacted
                .iter()
                .all(|e| e.quote.len() <= crate::limits::NAME_BYTES),
            "compacted quotes must stay within NAME_BYTES"
        );

        let p_2893_p1_and_p6 = format!(
            "{}\n{}",
            page_text(
                1,
                "DECIMALS ANGLES\n\
                 .XX: .01[0.3] 2\n\
                 .XXX: .005[0.13]\n\
                 LEAD STYLE\n\
                 -1: -01 THRU -50 (-S, -D, -T)\n\
                 -1=.100[2.54] FILL EVERY POSITION\n\
                 TERMINAL SPACE SPEC.\n\
                 ROW SPECIFICATION (SEE TABLE 2)\n\
                 PLATING SPECIFICATION\n\
                 TSW-XXX-XX-XXX-X-XX-XXX\n\
                 SEE TABLE 1\n\
                 -G: 10µ\" GOLD IN CONTACT AREA, 3µ\" GOLD ON TAIL\n\
                 -T: MATTE TIN CONTACT AND TAIL\n\
                 -S: 30µ\" SELECTIVE GOLD IN CONTACT AREA, MATTE TIN ON TAIL\n\
                 -H: 30µ\" HEAVY GOLD IN CONTACT AREA, 3µ\" GOLD ON TAIL\n\
                 -L: 10µ\" LIGHT SELECTIVE GOLD IN CONTACT AREA, MATTE TIN ON TAIL\n\
                 -S: SINGLE\n\
                 -D: DOUBLE\n\
                 -T: TRIPLE\n\
                 -BLANK= STRAIGHT\n\
                 -RA= RIGHT ANGLE\n",
            ),
            page_text(
                6,
                "PROPRIETARY NOTE * *\n\
                 .025 SQ 0.64 REF (TYP)\n\
                 FIG 6 (-26 LEAD STYLE)\n\
                 DWG. NO. TSW-XXX-XX-XXX-X-XX-XXX\n\
                 PHONE: 812-944-6733 FAX: 812-948-5047\n",
            ),
        );
        // 2893@r2 fake `-Z` on p. 1 with `from_image: true` MUST be strictly refused.
        let (st_2893_fake_z, _) = run_scheme_with(
            "Samtec TSW-102-07-Z-S",
            1,
            "",
            2,
            &p_2893_p1_and_p6,
            r#"{"value":"TSW-102-07-Z-S","scheme":{"segments":[
                {"text":"TSW","quote":"TSW-XXX-XX-XXX-X-XX-XXX","page":1},
                {"text":"-1","quote":"-1: -01 THRU -50 (-S, -D, -T)","page":1},
                {"text":"02","quote":"-1: -01 THRU -50 (-S, -D, -T)","page":1},
                {"text":"-07","quote":"LEAD STYLE: SEE TABLE 1","page":6,"from_image":true},
                {"text":"-Z","quote":"-Z: ZINC PLATING","page":1,"from_image":true},
                {"text":"-S","quote":"-S: SINGLE","page":1}
            ]}}"#,
        )?;
        assert!(
            st_2893_fake_z.mpn.is_empty()
                && st_2893_fake_z.note.contains("-Z")
                && st_2893_fake_z.note.contains("without artwork/OCR evidence"),
            "2893@r2 fake -Z on text-bearing p. 1 via from_image MUST be refused for lacking artwork/OCR evidence (got mpn={}, note={})",
            st_2893_fake_z.mpn,
            st_2893_fake_z.note
        );
        // 2893@r2 real `-07` on artwork Table 1 (p. 6) with real `-G` on p. 1 MUST PASS as Unverified!
        let (st_2893_ok, reqs_2893_ok) = run_scheme_with(
            "Samtec TSW-102-07-G-S",
            1,
            "",
            2,
            &p_2893_p1_and_p6,
            r#"{"value":"TSW-102-07-G-S","scheme":{"segments":[
                {"text":"TSW","quote":"TSW-XXX-XX-XXX-X-XX-XXX","page":1},
                {"text":"-1","quote":"-1: -01 THRU -50 (-S, -D, -T)","page":1},
                {"text":"02","quote":"-1: -01 THRU -50 (-S, -D, -T)","page":1},
                {"text":"-07","quote":"LEAD STYLE: SEE TABLE 1","page":6,"from_image":true},
                {"text":"-G","quote":"-G: 10µ\" GOLD IN CONTACT AREA, 3µ\" GOLD ON TAIL","page":1},
                {"text":"-S","quote":"-S: SINGLE","page":1}
            ]}}"#,
        )?;
        assert_eq!(
            st_2893_ok.mpn, "TSW-102-07-G-S",
            "2893@r2 real -07 on p. 6 artwork table must pass as Unverified (note: {})",
            st_2893_ok.note
        );
        let rec_2893 = reqs_2893_ok
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for 2893@r2")?;
        assert_eq!(rec_2893.status, Status::Unverified);
        assert!(rec_2893.check().is_ok());

        // 1857@orig (GCT MEM2075): fake `999` via `from_image: true` on p. 1 MUST be strictly refused,
        // while real `140` from Ordering Grid still PASSES as Settled / High!
        let p_1857 = page_text(
            1,
            "Locating Post\n\
             01 = With\n\
             Packing Options\n\
             A = Tape & Reel (1000 per Reel)\n\
             Switch\n\
             00 = Normally Open\n\
             MEM2075\n\
             Ordering Grid\n\
             00 140 01 A\n\
             Tolerances (Except as Noted)\n\
             X.X ±0.25\n\
             X.XX ±0.15\n\
             X.XXX ±0.100\n\
             ±1°\n\
             MEM2075 Micro SD Memory Card Connector,1.40mm Profile\n\
             SMT, Push-Push, with Normally open Switch\n",
        );
        let (st_1857_fake, _) = run_scheme_with(
            "GCT (Global Connector Technology) MEM2075-00-999-01-A",
            1,
            "",
            8,
            &p_1857,
            r#"{"value":"MEM2075-00-999-01-A","scheme":{"segments":[
                {"text":"MEM2075","quote":"MEM2075 Micro SD Memory Card Connector,1.40mm Profile"},
                {"text":"-"},
                {"text":"00","quote":"00 = Normally Open"},
                {"text":"-"},
                {"text":"999","quote":"999 = Fake","from_image":true},
                {"text":"-"},
                {"text":"01","quote":"01 = With"},
                {"text":"-"},
                {"text":"A","quote":"A = Tape & Reel (1000 per Reel)"}
            ]}}"#,
        )?;
        assert!(
            st_1857_fake.mpn.is_empty()
                && st_1857_fake.note.contains("999")
                && st_1857_fake.note.contains("without artwork/OCR evidence"),
            "1857@orig fake 999 via from_image on text-bearing Ordering Grid p. 1 MUST be refused for lacking artwork/OCR evidence (got mpn={}, note={})",
            st_1857_fake.mpn,
            st_1857_fake.note
        );
        let (st_1857_ok, reqs_1857_ok) = run_scheme_with(
            "GCT (Global Connector Technology) MEM2075-00-140-01-A",
            1,
            "",
            8,
            &p_1857,
            r#"{"value":"MEM2075-00-140-01-A","scheme":{"segments":[
                {"text":"MEM2075","quote":"MEM2075 Micro SD Memory Card Connector,1.40mm Profile"},
                {"text":"-"},
                {"text":"00","quote":"00 = Normally Open"},
                {"text":"-"},
                {"text":"140","quote":"00 140 01 A"},
                {"text":"-"},
                {"text":"01","quote":"01 = With"},
                {"text":"-"},
                {"text":"A","quote":"A = Tape & Reel (1000 per Reel)"}
            ]}}"#,
        )?;
        assert_eq!(
            st_1857_ok.mpn, "MEM2075-00-140-01-A",
            "1857@orig real 140 from Ordering Grid must settle cleanly (note: {})",
            st_1857_ok.note
        );
        let rec_1857 = reqs_1857_ok
            .iter()
            .find_map(|r| match r {
                Request::Record { decisions } => decisions.first(),
                _ => None,
            })
            .ok_or("expected recorded decision for 1857@orig")?;
        assert_eq!(rec_1857.status, Status::Settled);
        assert!(rec_1857.check().is_ok());

        Ok(())
    }
}
