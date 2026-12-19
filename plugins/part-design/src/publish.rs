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
use alloc::collections::BTreeMap;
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
    state
        .sheets
        .iter()
        .find(|s| s.title == state.pages.document)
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
const FALLBACK_REVIEW_LOCATION: &str = "page text outside ordering table (confirm identity)";

fn is_review_only_location(location: &str) -> bool {
    matches!(
        location,
        UNLABELLED_NUMERIC_LOCATION | NON_MPN_LABEL_LOCATION | FALLBACK_REVIEW_LOCATION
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
    let is_pos_single = |w: &str| {
        matches!(
            w,
            "spn" | "mpn" | "p/n" | "pn" | "orderable" | "sap"
        )
    };
    let is_pos_pair = |prev: &str, curr: &str| {
        matches!(
            (prev, curr),
            ("part", "number" | "no" | "num" | "#" | "id" | "code")
                | ("sales", "part" | "number" | "no")
                | ("order" | "ordering", "code" | "number" | "no" | "part" | "id")
                | ("orderable", "part" | "device" | "code" | "number")
                | ("catalog" | "catalogue" | "cat", "number" | "no" | "code")
                | ("type" | "model" | "product" | "article" | "item" | "material", "number" | "no" | "code")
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

/// Whether `line_words` sits in a detected ordering table whose header names
/// an identity / orderable-part column.
fn in_ordering_identity_table(
    line_words: &[String],
    table: Option<&(String, Vec<String>)>,
) -> bool {
    let Some((rows, header)) = table else {
        return false;
    };
    if rows.is_empty() || shape(line_words) != *rows {
        return false;
    }
    header.iter().any(|h| {
        matches!(
            h.as_str(),
            "part"
                | "order"
                | "ordering"
                | "orderable"
                | "mpn"
                | "spn"
                | "p/n"
                | "pn"
                | "code"
                | "device"
                | "model"
                | "type"
                | "catalog"
                | "catalogue"
                | "number"
                | "no"
                | "product"
                | "material"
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
            (w[0].as_str(), w[1].as_str()),
            ("ordering", "information" | "info" | "code" | "codes" | "guide" | "table")
                | ("orderable", "part" | "parts" | "device" | "devices" | "number" | "numbers")
                | ("packaging", "information" | "info")
                | ("part", "numbering")
                | ("order", "information" | "code" | "codes")
        )
    })
}

/// How strongly a printed match on a page establishes MPN identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchStatus {
    /// Confirmed by an explicit positive part-number label or ordering table
    /// (or an unflagged alphanumeric MPN).
    Verified = 3,
    /// Matched directly under a non-MPN metadata label (e.g. `Document number`,
    /// `Table`, `Revision`).
    NonMpnLabel = 2,
    /// Purely numeric match with no identity label or ordering-table column
    /// (e.g. pin diagram labels `5 6 7 8`, page number `44`).
    UnlabelledNumeric = 1,
}

/// The best rank `page` of `text` prints one of `decision`'s numbers at:
/// its runs with a digit, as [`number_decision`] holds a part number has
/// (the maker's name, printed on the title page, is no hit). Respects line
/// and multi-space/tab cell boundaries, disqualifies non-MPN metadata fields
/// (`Document number`, `Table`, `Revision`), and gates pure-numeric candidates
/// on explicit identity context so unrelated bitfields/pin rows never match.
fn page_rank(text: &str, page: u32, decision: &Decision, rows: &str) -> Option<u32> {
    let pages = pages_of(text);
    let page_tok = pages.iter().find(|p| p.page == page)?;
    let mut best = None;
    for candidate in decision
        .candidates
        .iter()
        .filter(|c| has_digit(&c.value))
    {
        let run: Vec<String> = candidate.value.split_whitespace().map(word).collect();
        let pure_numeric = !has_letter(&candidate.value);
        for line in &page_tok.lines {
            let mut offset = 0usize;
            for cell in &line.cells {
                if let Some((at, end)) = printed_span_in_cell(cell, &run) {
                    let abs_at = offset + at;
                    let abs_end = offset + end;
                    let label = label_before(&line.words, abs_at);
                    if label == LabelKind::NonMpnMetadata {
                        offset += cell.len();
                        continue;
                    }
                    let in_table = in_ordering_identity_table(&line.words, page_tok.table.as_ref());
                    if pure_numeric && label != LabelKind::PositiveIdentity && !in_table {
                        offset += cell.len();
                        continue;
                    }
                    let score = if (!rows.is_empty() && shape(&line.words) == rows)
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

/// A word as a page or a name has it, for comparing: no punctuation at
/// its ends, any case.
fn word(token: &str) -> String {
    token
        .trim_matches(|c: char| {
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
            )
        })
        .to_lowercase()
}

/// Whether `s` is non-empty and consists solely of ASCII digits.
fn is_pure_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Split one line of extracted page text into layout cells at tabs (`\t`) or
/// runs of 2+ consecutive spaces (`  `), tokenizing each cell with [`word`].
/// Single-spaced digit groups such as `"0 273 141 185"` stay in one cell,
/// while adjacent table columns and separate lines remain distinct cells so
/// compact matching never combines unrelated fields.
fn split_cells(line: &str) -> Vec<Vec<String>> {
    let mut cells = Vec::new();
    let mut current = Vec::new();
    let mut token = String::new();
    let mut spaces = 0usize;
    let flush_token = |token: &mut String, current: &mut Vec<String>| {
        if !token.is_empty() {
            let w = word(token);
            token.clear();
            if !w.is_empty() {
                current.push(w);
            }
        }
    };
    let flush_cell = |current: &mut Vec<String>, cells: &mut Vec<Vec<String>>| {
        if !current.is_empty() {
            cells.push(core::mem::take(current));
        }
    };
    for ch in line.chars() {
        if ch == '\t' {
            flush_token(&mut token, &mut current);
            flush_cell(&mut current, &mut cells);
            spaces = 0;
        } else if ch.is_whitespace() {
            flush_token(&mut token, &mut current);
            spaces = spaces.saturating_add(1);
            if spaces >= 2 {
                flush_cell(&mut current, &mut cells);
            }
        } else {
            spaces = 0;
            token.push(ch);
        }
    }
    flush_token(&mut token, &mut current);
    flush_cell(&mut current, &mut cells);
    cells
}

/// One line of extracted page text: its full word sequence plus layout cells
/// split on tabs / 2+ spaces so adjacent table columns are never concatenated.
struct PageLine {
    words: Vec<String>,
    cells: Vec<Vec<String>>,
}

/// Parsed tokens of one page: flattened words (for non-numeric multi-word
/// names/quotes), line/cell-scoped token lists (for numeric & identity-context
/// matching), and the page's detected ordering table (if any).
struct PageTokens {
    page: u32,
    words: Vec<String>,
    lines: Vec<PageLine>,
    table: Option<(String, Vec<String>)>,
}

/// The words, lines, layout cells, and ordering table of each page of `text`,
/// as the document-text entry marks pages (`=== page N ===`).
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
                table: None,
            });
            continue;
        }
        if let Some(cur) = pages.last_mut() {
            let cells = split_cells(line);
            if !cells.is_empty() {
                let mut line_words = Vec::new();
                for cell in &cells {
                    line_words.extend(cell.iter().cloned());
                }
                cur.words.extend(line_words.iter().cloned());
                cur.lines.push(PageLine {
                    words: line_words,
                    cells,
                });
            }
        }
    }
    for p in &mut pages {
        let all_lines: Vec<Vec<String>> = p.lines.iter().map(|l| l.words.clone()).collect();
        p.table = table_of(&all_lines);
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
    // 2. Space-grouped compact match for digit-bearing identifiers
    //    (e.g. "0273141185" <-> ["0", "273", "141", "185"]).
    if !words.iter().all(|w| has_digit(w)) {
        return None;
    }
    let compact: String = words.iter().map(String::as_str).collect();
    if compact.is_empty() {
        return None;
    }
    for start in 0..cell.len() {
        let mut joined = String::new();
        for (offset, tok) in cell[start..].iter().enumerate() {
            if tok.is_empty() || !has_digit(tok) {
                break;
            }
            joined.push_str(tok);
            if joined.len() == compact.len() {
                let end = start + offset + 1;
                if joined == compact && numeric_boundaries_ok(cell, start, end) {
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

/// Whether `words` stand on `page` one after another (exact contiguous words).
fn printed_on(page: &[String], words: &[String]) -> bool {
    !words.is_empty() && page.windows(words.len()).any(|w| w == words)
}

/// One matched run from `state.part` on a page, with its exact printed quote,
/// identity verification status, and whether an explicit positive identity
/// label (`Part Number`, `SPN`, `Order Code`, etc.) directly preceded it.
struct MatchedRun {
    value: String,
    page: u32,
    quote: String,
    status: MatchStatus,
    explicit_label: bool,
}

/// Matched runs of `name`'s words with the best matching page, exact
/// space-joined printed tokens, and identity-context classification.
/// Digit-bearing runs match strictly inside a single line/cell with whole
/// numeric identifier boundaries; non-MPN labels (`Document number`, `Table`,
/// `Revision`) disqualify auto-verification, and pure-numeric runs require
/// positive identity context (`Part Number`, `SPN`, ordering-table column).
fn printed_runs_quoted(
    name: &[&str],
    pages: &[PageTokens],
    on: &[u32],
) -> Vec<MatchedRun> {
    let words: Vec<String> = name.iter().map(|w| word(w)).collect();
    let mut runs: Vec<(usize, usize, u32, String, MatchStatus, bool)> = Vec::new();
    for length in (1..=words.len()).rev() {
        for from in 0..=words.len() - length {
            let to = from + length;
            if runs.iter().any(|(a, b, _, _, _, _)| *a <= from && to <= *b) {
                continue;
            }
            let slice = &words[from..to];
            let has_any_digit = slice.iter().any(|w| has_digit(w));
            let has_any_letter = slice.iter().any(|w| has_letter(w));
            let mut best: Option<(u32, String, MatchStatus, bool)> = None;
            for p in pages.iter().filter(|p| on.is_empty() || on.contains(&p.page)) {
                if has_any_digit {
                    for line in &p.lines {
                        let mut offset = 0usize;
                        for cell in &line.cells {
                            if let Some((s, e)) = printed_span_in_cell(cell, slice) {
                                let abs_start = offset + s;
                                let label = label_before(&line.words, abs_start);
                                let in_table =
                                    in_ordering_identity_table(&line.words, p.table.as_ref());
                                let (status, explicit) = match label {
                                    LabelKind::PositiveIdentity => (MatchStatus::Verified, true),
                                    LabelKind::NonMpnMetadata => (MatchStatus::NonMpnLabel, false),
                                    LabelKind::None => {
                                        if has_any_letter || in_table {
                                            (MatchStatus::Verified, false)
                                        } else {
                                            (MatchStatus::UnlabelledNumeric, false)
                                        }
                                    }
                                };
                                let quote = cell[s..e].join(" ");
                                let better = best.as_ref().is_none_or(|(_, _, bs, be)| {
                                    (status, explicit) > (*bs, *be)
                                });
                                if better {
                                    best = Some((p.page, quote, status, explicit));
                                }
                            }
                            offset += cell.len();
                        }
                    }
                } else if let Some(at) =
                    p.words.windows(slice.len()).position(|w| w == slice)
                    && best.is_none()
                {
                    best = Some((
                        p.page,
                        p.words[at..at + slice.len()].join(" "),
                        MatchStatus::Verified,
                        false,
                    ));
                }
            }
            if let Some((page, quote, status, explicit)) = best {
                runs.push((from, to, page, quote, status, explicit));
            }
        }
    }
    runs.sort_by_key(|(from, _, _, _, _, _)| *from);
    runs.into_iter()
        .map(|(from, to, page, quote, status, explicit_label)| MatchedRun {
            value: name[from..to].join(" "),
            page,
            quote,
            status,
            explicit_label,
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

fn on_page(state: &State, page: u32, location: &str, quote: &str) -> Evidence {
    Evidence {
        source: Source::Document,
        reference: state.pages.document.clone(),
        page,
        location: location.into(),
        quote: quote.into(),
    }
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
    Decision {
        id: "part/number".into(),
        kind: KIND_NUMBER.into(),
        question: crate::pins::cut(format!(
            "Which words of \"{}\" are the manufacturer's part number?",
            state.part
        )),
        candidates: runs
            .into_iter()
            .map(|m| {
                let shown = if m.quote.eq_ignore_ascii_case(&m.value) {
                    m.value.clone()
                } else {
                    m.quote.clone()
                };
                let (location, title) = match m.status {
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
                        let anchored = fallback_anchored_table
                            || m.explicit_label
                            || (fallback_ordering_page && has_letter(&m.value));
                        if fallback_page && !anchored {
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
                Candidate {
                    title: crate::pins::cut(title),
                    evidence: vec![on_page(state, m.page, location, &shown)],
                    value: m.value,
                }
            })
            .collect(),
        answer: None,
        status: Status::Person,
    }
}

/// The manufacturer's decision: each alphabetic run of the rest of the name
/// that the pages read print; the alphabetic rest as typed when they print
/// none of it. Pure-digit order codes are never recommended as manufacturers.
fn maker_decision(state: &State, text: &str) -> Decision {
    let rest = rest_of(&state.part, &state.mpn);
    let pages = pages_of(text);
    let mut candidates: Vec<Candidate> = printed_runs(&rest, &pages, &[])
        .into_iter()
        .filter(|(run, _)| has_letter(run))
        .take(MAX_CANDIDATES)
        .map(|(run, page)| Candidate {
            title: crate::pins::cut(format!("{run}, as page {page} prints it")),
            evidence: vec![on_page(state, page, "page text", &run)],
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
pub fn named(state: &mut State, action: &str, values: &str) -> Vec<Request> {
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
    if action != crate::APPLY {
        state.asking = None;
        return unpublished(
            state,
            "the person kept it as drafts, naming no manufacturer",
        );
    }
    let named: Named = decode!(state, values, "the person's answer");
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
        "person",
        "Named by the person: the name and the pages read name no manufacturer.".into(),
        vec![verified("person", true, "")],
        Confidence::High,
    ));
    decided.status = Status::Settled;
    state.manufacturer = maker;
    let mut requests = vec![Request::Record {
        decisions: vec![decided],
    }];
    requests.extend(crate::ratings::start(state));
    requests
}

/// No page looked at prints a run of the part's name: the run ends
/// unpublished, naming the pages.
fn number_none(state: &mut State) -> Vec<Request> {
    let first = number_page(state);
    let pages = if state.number_page > first {
        format!("pages {first} to {}", state.number_page)
    } else {
        format!("page {first}")
    };
    let why = format!(
        "no word of \"{}\" is printed on {pages} as a part number; give the part number as the datasheet prints it",
        state.part
    );
    unpublished(state, &why)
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
                merge_scan_groups(state, scan.draft_id, &scan.groups, scan.overflow_nonblocking);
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
            merge_scan_groups(state, scan.draft_id, &scan.groups, scan.overflow_nonblocking);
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
                ("document", state.pages.document.clone()),
                ("pages", name_pages(state)),
            ]),
            &["/text"],
            false,
        ),
        "pub-more" => call(
            "assist.document_text",
            crate::text_map(&[
                ("document", state.pages.document.clone()),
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
                        .all(|e| is_review_only_location(&e.location))
                })
            {
                // Review-only MPN matches (unlabelled numbers, non-MPN metadata
                // fields like Document number / Table, unanchored fallback hits,
                // or visual-only pages) must emit NO automatic recommendation.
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
    let page = only
        .evidence
        .iter()
        .find(|e| {
            e.source == Source::Document
                && e.page > 0
                && !is_review_only_location(&e.location)
        })
        .map(|e| e.page)?;
    Some((only, page))
}

/// Settle `part/number` automatically when it has one verified datasheet
/// candidate (and never auto-settle a digitless word when `state.part` has a
/// digit-bearing code); otherwise ask the person to choose.
fn settle_number(state: &mut State, decision: Decision) -> Vec<Request> {
    if let Some((only, page)) = single_verified(&decision)
        && (!has_digit(&state.part) || has_digit(&only.value))
    {
        let value = only.value.clone();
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
    put(state, "pub-number", Phase::PartNumber, decision, "")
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
            // A following page that cannot be read ends the search there.
            "pub-more" => return number_none(state),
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
            "pub-check"
            | "pub-dependency"
            | "pub-blocked"
            | "pub-check-meta"
            | "pub-check-codes"
            | "pub-check-page"
            | "pub-check-examples" => {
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
                state.number_page_blind = !crate::searchable(&text.text);
            } else if crate::searchable(&text.text) {
                state.number_page_blind = false;
            }
            let page = state.number_page;
            let lines = lines_of(&text.text, page);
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
                        return number_none(state);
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
                        return number_none(state);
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
                        let blocking = fields
                            .get(&blocks_key)
                            .and_then(|v| v.as_deref())
                            .is_some();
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
            decision.answer = Some(answer(
                &chosen,
                "person",
                "Chosen by the person.".into(),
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
        _ => Vec::new(),
    }
}

/// The person's choice on one of this step's cards.
pub fn answered(state: &mut State, what: &str, values: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Chosen {
        #[serde(default)]
        value: String,
    }
    let chosen: Chosen = decode!(state, values, "the person's answer");
    let Some(asked) = state.asking.clone() else {
        return Vec::new();
    };
    // Not one of the candidates: the card is shown again.
    let Some(taken) = asked.candidates.iter().find(|c| c.value == chosen.value) else {
        let phase = match what {
            "pub-number" => Phase::PartNumber,
            "pub-maker" => Phase::Manufacturer,
            _ => Phase::Publish,
        };
        return ask(state, what, phase);
    };
    // The folder: recorded once the write answers, with what it wrote; or
    // now, kept in this project.
    if what == "pub-folder" {
        state.asking = None;
        state.folder_choice = taken.value.clone();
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
            "person",
            "Chosen by the person.".into(),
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
    let printed = taken
        .evidence
        .iter()
        .any(|e| e.source == Source::Document && e.page > 0);
    let mut settled = decision(
        &asked.id,
        &asked.kind,
        asked.question.clone(),
        answer(
            &taken.value,
            "person",
            "Chosen by the person.".into(),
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
    );
    settled.candidates = asked.candidates.clone();
    state.asking = None;
    let mut requests = vec![Request::Record {
        decisions: vec![settled],
    }];
    requests.extend(match what {
        "pub-number" => {
            state.mpn = taken.value.clone();
            ask(state, "pub-reread", Phase::Manufacturer)
        }
        "pub-maker" => {
            state.manufacturer = taken.value.clone();
            crate::ratings::start(state)
        }
        _ if taken.value == PUBLISH => {
            let label = crate::pins::cut(format!("Publish {}", state.mpn));
            let mut publish = vec![Request::Checkpoint { label }];
            publish.extend(ask(state, "pub-publish", Phase::Publish));
            publish
        }
        _ => unpublished(state, "the person kept it as drafts"),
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
    fn space_grouped_numeric_order_code_matches_and_never_swaps_maker_for_mpn()
    -> Result<(), String> {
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
            vec!["273141185"],             // missing leading zero (suffix)
            vec!["273", "141", "185"],     // spaced suffix
            vec!["0273141"],               // missing tail (prefix)
            vec!["0", "273", "141"],       // spaced prefix
            vec!["273141"],                // interior compact
            vec!["273", "141"],            // interior spaced
            vec!["273"],                   // single-token exact interior
            vec!["0"],                     // single-token exact leading
            vec!["185"],                   // single-token exact trailing
            vec!["00273141185"],           // extra leading zero
            vec!["0273141186"],            // wrong last digit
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
        for good_part in ["Bosch Sensortec 0273141185", "Bosch Sensortec 0 273 141 185"] {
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
        for (part, expected) in [
            ("TI LM358DR", "LM358DR"),
            ("TI SN74HC595DR", "SN74HC595DR"),
        ] {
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
                return Err(format!("expected review-only Decide for {bogus}, got {reqs:?}"));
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
        assert_eq!(fb_dec.candidates[0].evidence[0].location, FALLBACK_REVIEW_LOCATION);
        assert!(single_verified(&fb_dec).is_none());
        let fb_reqs = settle_number(&mut fb, fb_dec);
        let Some(Request::Decide { recommended, .. }) = fb_reqs.first() else {
            return Err(format!("expected review-only Decide for unanchored fallback, got {fb_reqs:?}"));
        };
        assert!(recommended.is_empty());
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
            let _ = replied(&mut state, "pub-dependency", String::new(), &view, None, false);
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
            return Err(format!("expected Request::Decide for visual MPN, got {reqs:?}"));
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
    fn truncated_large_component_check_groups_findings_and_reaches_part_publish() -> Result<(), String> {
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
            return Err(format!("expected pub-check-meta Request::Data, got {reqs:?}"));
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
            return Err(format!("expected pub-check-codes Request::Data, got {reqs:?}"));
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
            return Err(format!("expected pub-check-examples Request::Data, got {reqs:?}"));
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
            return Err(format!("expected part.publish Request::Decide, got {reqs:?}"));
        };
        assert_eq!(decision.kind, KIND_PUBLISH);
        assert_eq!(decision.candidates[0].value, KEEP);
        assert_eq!(decision.candidates[1].value, PUBLISH);
        assert_eq!(state.review_findings.len(), 3);
        assert!(state.review_findings.iter().any(|f| f.draft == 28 && f.code == "footprint.mask_web" && f.count == 52));
        assert!(state.review_findings.iter().any(|f| f.draft == 25 && f.code == "function.drive_unspecified" && f.count == 186 && f.example.contains("GPIO0")));
        assert!(state.review_findings.iter().any(|f| f.draft == 25 && f.code == "pinout.unreviewed" && f.count == 1 && f.example.contains("57 imported terminals")));
        Ok(())
    }

    #[test]
    fn paged_check_scan_preserves_late_blocking_finding_when_codes_are_also_cut() -> Result<(), String> {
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
                assert!(want.contains(&"/result/findings/199/message".to_string()), "{want:?}");
                assert!(want.contains(&"/result/findings/0/message".to_string()), "{want:?}");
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
        assert!(pages >= 7, "expected paged reads across 200 findings, got {pages}");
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
            state
                .stages
                .iter()
                .any(|s| s.reason.contains("The complete draft checks could not be read")),
            "{:?}",
            state.stages
        );
        Ok(())
    }
}
