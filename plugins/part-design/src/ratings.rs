//! Before drafting the Part, bind each rated specification to a printed passage.
//! The engine dry run resolves the actual field revisions, units, signed values,
//! ranges, conditions and bounds.
use crate::{Phase, State, answer, ask, decision, decoded, json, text_map, verified};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Candidate, Confidence, Evidence, Refusal, Request, Source, Status,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Ratings {
    text: String,
    rows: Vec<Rating>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde", deny_unknown_fields)]
struct Rating {
    field: String,
    meaning: String,
    value: String,
    label: String,
    page: u32,
    quote: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    conditions: Vec<String>,
}

pub fn start(state: &mut State) -> Vec<Request> {
    state.ratings = Ratings::default();
    if !valid_title(&state.pages.document) {
        return omit(state, "The document has no usable filename to cite.");
    }
    let next = if state.pages.ratings.is_empty() {
        "pub-part"
    } else {
        "ratings-read"
    };
    ask(state, next, Phase::PartDraft)
}

fn title(document: &str) -> &str {
    document
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
}

fn valid_title(document: &str) -> bool {
    let title = title(document);
    !title.is_empty() && title.len() <= 256 && !title.chars().any(char::is_control)
}

pub fn draft_params(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct DraftPart<'a> {
        component: u64,
        manufacturer: &'a str,
        mpn: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        datasheet: Option<Sheet<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Sheet<'a> {
        title: &'a str,
        ratings: Vec<Spec<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Citation<'a> {
        page: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        location: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quote: Option<&'a str>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Spec<'a> {
        field: &'a str,
        meaning: &'a str,
        value: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<&'a str>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        conditions: Vec<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        citation: Option<Citation<'a>>,
    }
    let title = title(&state.pages.document);
    json(&DraftPart {
        component: state.root_id,
        manufacturer: &state.manufacturer,
        mpn: &state.mpn,
        datasheet: valid_title(&state.pages.document).then(|| Sheet {
            title,
            ratings: state
                .ratings
                .rows
                .iter()
                .map(|r| {
                    let kind = allowed_field(&r.field, &r.meaning, &r.kind, &r.label);
                    let location = if !r.location.trim().is_empty() {
                        Some(r.location.trim())
                    } else if !r.label.trim().is_empty() {
                        Some(r.label.trim())
                    } else {
                        None
                    };
                    let quote = (!r.quote.trim().is_empty()).then_some(r.quote.as_str());
                    Spec {
                        field: &r.field,
                        meaning: &r.meaning,
                        value: &r.value,
                        kind,
                        conditions: r
                            .conditions
                            .iter()
                            .map(|c| c.trim())
                            .filter(|c| !c.is_empty())
                            .collect(),
                        citation: (r.page > 0).then_some(Citation {
                            page: r.page,
                            location,
                            quote,
                        }),
                    }
                })
                .collect(),
        }),
    })
}

pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    Some(match what {
        "ratings-read" => Request::Call {
            id,
            entry: "assist.document_text".into(),
            params: text_map(&[
                ("document", state.pages.document.clone()),
                (
                    "pages",
                    state
                        .pages
                        .ratings
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ]),
            want: Vec::new(),
            dry_run: false,
        },
        "ratings-model" => Request::Model {
            id,
            prompt: "ratings".into(),
            values: text_map(&[("part", format!("{} {}", state.manufacturer, state.mpn))]),
            context: vec![state.ratings.text.clone()],
            schema: "ratings".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "ratings-cite" => Request::Data {
            id,
            file: state.ratings.text.clone(),
            want: vec!["/text".into()],
        },
        "ratings-check" => Request::Call {
            id,
            entry: "library.draft_part".into(),
            params: draft_params(state),
            want: Vec::new(),
            dry_run: true,
        },
        _ => return None,
    })
}

pub(super) fn omit(state: &mut State, why: &str) -> Vec<Request> {
    state.ratings = Ratings::default();
    state.flag(
        "ratings.omitted",
        None,
        crate::pins::cut(format!("Ratings omitted. {why}")),
    );
    ask(state, "pub-part", Phase::PartDraft)
}

pub fn modelled(state: &mut State, answers: &[String], _said: String) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        ratings: Vec<Rating>,
    }
    let Some(read) = answers
        .first()
        .and_then(|s| decoded::<Read>(s, "the ratings").ok())
    else {
        return omit(state, "The model response could not be read.");
    };
    if read.ratings.is_empty() {
        return omit(state, "No unambiguous specifications were found.");
    }
    if read.ratings.len() > 16
        || read.ratings.iter().any(|r| {
            r.field.len() > 64
                || r.label.len() > 64
                || r.location.len() > 128
                || r.value.len() > 64
                || r.quote.len() > 256
                || r.conditions.len() > 8
                || r.conditions
                    .iter()
                    .any(|c| c.len() > 128 || c.chars().any(char::is_control))
                || !matches!(
                    r.meaning.as_str(),
                    "minimum_rating" | "exact_nominal" | "maximum_limit" | "typical"
                )
                || !matches!(
                    r.kind.as_str(),
                    "" | "nominal" | "capability" | "limit" | "operating_range" | "typical"
                )
        })
    {
        return omit(
            state,
            "The response exceeds the rating limits or uses an unknown comparison.",
        );
    }
    state.ratings.rows = read.ratings;
    ask(state, "ratings-cite", Phase::PartDraft)
}

/// Validate standard field ↔ comparison meaning ↔ semantic kind, explicitly
/// separating continuous current capability from protective current limits.
fn allowed_field(field: &str, meaning: &str, kind: &str, label: &str) -> Option<&'static str> {
    let label_lower = label.to_ascii_lowercase();
    let looks_like_current_limit = label_lower.contains("current limit")
        || label_lower.contains("short-circuit")
        || label_lower.contains("short circuit")
        || label_lower.contains("foldback")
        || label_lower.contains("overload")
        || label_lower.contains("clamp");
    match (field, meaning) {
        ("Resistance" | "Capacitance" | "Inductance" | "Input voltage", "exact_nominal") => {
            matches!(kind, "" | "nominal").then_some("nominal")
        }
        ("Output voltage", "exact_nominal") => matches!(kind, "" | "nominal").then_some("nominal"),
        ("Output voltage", "typical") => matches!(kind, "" | "typical").then_some("typical"),
        ("Frequency", "exact_nominal") => matches!(kind, "" | "nominal").then_some("nominal"),
        ("Frequency", "minimum_rating") => {
            matches!(kind, "" | "capability").then_some("capability")
        }
        ("Frequency", "maximum_limit") => matches!(kind, "" | "limit").then_some("limit"),
        ("Frequency", "typical") => matches!(kind, "" | "typical").then_some("typical"),
        ("Rated current" | "Output current", "minimum_rating") => {
            (!looks_like_current_limit && matches!(kind, "" | "capability")).then_some("capability")
        }
        ("Current limit", "maximum_limit" | "minimum_rating" | "typical") => {
            matches!(kind, "" | "limit").then_some("limit")
        }
        (
            "Rated power" | "Rated voltage" | "Drain-source voltage (VDS)" | "Saturation current",
            "minimum_rating",
        ) => matches!(kind, "" | "capability").then_some("capability"),
        ("Supply voltage" | "Operating temperature", "minimum_rating") => {
            matches!(kind, "" | "operating_range").then_some("operating_range")
        }
        ("Gain-bandwidth product" | "Slew rate", "typical") => {
            matches!(kind, "" | "typical").then_some("typical")
        }
        ("Gain-bandwidth product" | "Slew rate", "minimum_rating") => {
            matches!(kind, "" | "capability").then_some("capability")
        }
        (
            "Dropout voltage" | "Quiescent current" | "On-resistance (RDS(on))" | "ESR",
            "maximum_limit",
        ) => matches!(kind, "" | "limit").then_some("limit"),
        (
            "Dropout voltage" | "Quiescent current" | "On-resistance (RDS(on))" | "ESR",
            "typical",
        ) => matches!(kind, "" | "typical").then_some("typical"),
        ("Forward voltage" | "Gate threshold voltage (VGS(th))", "exact_nominal") => {
            matches!(kind, "" | "nominal").then_some("nominal")
        }
        ("Forward voltage" | "Gate threshold voltage (VGS(th))", "maximum_limit") => {
            matches!(kind, "" | "limit").then_some("limit")
        }
        ("Forward voltage" | "Gate threshold voltage (VGS(th))", "typical") => {
            matches!(kind, "" | "typical").then_some("typical")
        }
        _ => None,
    }
}

fn split_range_text(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    if let Some((a, b)) = trimmed.split_once("..") {
        return (!b.contains("..") && !a.trim().is_empty() && !b.trim().is_empty())
            .then_some((a.trim(), b.trim()));
    }
    for sep in ['–', '—', '~', '…'] {
        if let Some((a, b)) = trimmed.split_once(sep) {
            return (!b.contains(sep) && !a.trim().is_empty() && !b.trim().is_empty())
                .then_some((a.trim(), b.trim()));
        }
    }
    let bytes = trimmed.as_bytes();
    for i in 1..bytes.len().saturating_sub(2) {
        if bytes[i - 1].is_ascii_whitespace()
            && bytes[i].eq_ignore_ascii_case(&b't')
            && bytes[i + 1].eq_ignore_ascii_case(&b'o')
            && bytes[i + 2].is_ascii_whitespace()
        {
            let a = trimmed[..i].trim();
            let b = trimmed[i + 2..].trim();
            if !a.is_empty() && !b.is_empty() {
                return Some((a, b));
            }
        }
    }
    for sep in [" - ", " \u{2212} "] {
        if let Some((a, b)) = trimmed.split_once(sep) {
            return (!a.trim().is_empty() && !b.trim().is_empty())
                .then_some((a.trim(), b.trim()));
        }
    }
    None
}

/// Split a single printed number + unit token (e.g. `3.3 V`, `±200 mA`, `0.3 V/µs`, `-40 °C`).
fn split_number_unit(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let mut idx = 0;
    if let Some(first) = trimmed.chars().next()
        && matches!(first, '+' | '-' | '\u{2212}' | '±')
    {
        idx += first.len_utf8();
    } else if trimmed.starts_with("+/-") {
        idx += 3;
    }
    while let Some(ch) = trimmed[idx..].chars().next() {
        if ch.is_whitespace() {
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    let num_start = idx;
    let mut digits = 0usize;
    let mut saw_dot = false;
    while let Some(ch) = trimmed[idx..].chars().next() {
        if ch.is_ascii_digit() {
            digits += 1;
            idx += 1;
        } else if ch == '.' && !saw_dot {
            saw_dot = true;
            idx += 1;
        } else {
            break;
        }
    }
    if digits == 0 || num_start >= idx {
        return None;
    }
    let number = trimmed[..idx].trim();
    let unit = trimmed[idx..].trim();
    Some((number, unit))
}

/// Whether `token` matches `mpn` or is a variant-preserving prefix/family code
/// of `mpn` (e.g. `AP2112-3.3` for `AP2112K-3.3TRG1`, while rejecting `EXR-5`
/// for `EXR-6` and `AP2112-1.8` for `AP2112K-3.3TRG1`).
fn matches_mpn(token: &str, mpn: &str) -> bool {
    let clean = token.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
    if clean.is_empty() || mpn.is_empty() {
        return false;
    }
    if clean == mpn {
        return true;
    }
    if clean.len() >= 4 && mpn.starts_with(clean) {
        return true;
    }
    let t_parts: Vec<&str> = clean.split('-').collect();
    let m_parts: Vec<&str> = mpn.split('-').collect();
    if t_parts.len() >= 2
        && t_parts.len() <= m_parts.len()
        && t_parts[0].len() >= 4
        && t_parts
            .iter()
            .zip(m_parts.iter())
            .all(|(t, m)| !t.is_empty() && m.starts_with(t))
    {
        return true;
    }
    false
}

/// Extract numeric cores (digits with optional decimal point) from a string.
fn numeric_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut saw_dot = false;
            while i < bytes.len() {
                if bytes[i].is_ascii_digit() {
                    i += 1;
                } else if bytes[i] == b'.' && !saw_dot && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    saw_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(text[start..i].to_string());
        } else {
            i += 1;
        }
    }
    out
}

/// Normalize spaces and Unicode minus/en-dash for matching condition expressions against a source line.
fn compact_condition(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| if matches!(c, '\u{2212}' | '\u{2013}') { '-' } else { c })
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Canonical deduplicated set of normalized operating conditions for one rating.
fn condition_key(conditions: &[String]) -> Vec<String> {
    let mut key: Vec<String> = conditions
        .iter()
        .map(|c| compact_condition(c.trim().trim_start_matches('@').trim()))
        .filter(|c| !c.is_empty())
        .collect();
    key.sort();
    key.dedup();
    key
}

/// Collapse runs of whitespace (spaces, tabs, single line breaks, NBSP) to a
/// single ASCII space and normalize Unicode minus (`−`) to ASCII `-`.
fn normalize_evidence(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            out.push(if ch == '\u{2212}' { '-' } else { ch });
        }
    }
    out
}

/// Split `page` into paragraphs separated by blank lines (never bridging across
/// blank-line paragraph breaks), then yield each 1-, 2-, or 3-line sliding
/// window normalized with [`normalize_evidence`].
fn candidate_windows(page: &str) -> Vec<String> {
    let mut paragraphs: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for raw in page.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(core::mem::take(&mut current));
            }
        } else {
            current.push(trimmed);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }

    let mut windows = Vec::new();
    for para in &paragraphs {
        for start in 0..para.len() {
            let max_len = 3.min(para.len() - start);
            for len in 1..=max_len {
                let mut joined = String::new();
                for line in &para[start..start + len] {
                    for word in line.split_whitespace() {
                        if !joined.is_empty() {
                            joined.push(' ');
                        }
                        for ch in word.chars() {
                            joined.push(if ch == '\u{2212}' { '-' } else { ch });
                        }
                    }
                }
                windows.push(joined);
            }
        }
    }
    windows
}

/// Check that a token appears in `haystack` starting at or after `from` with
/// safe numeric/unit boundaries so `13.3` never matches `3.3`, `− 3.3` never
/// matches `3.3`, and `Vpp` / `mV` never match `V`.
fn find_bounded_token(haystack: &str, token: &str, from: usize, is_unit: bool) -> Option<usize> {
    let mut cursor = from;
    while let Some(rel) = haystack.get(cursor..)?.find(token) {
        let start = cursor + rel;
        let end = start + token.len();
        let left = &haystack[..start];
        let right = &haystack[end..];
        let signed = token.starts_with(['+', '-', '\u{2212}', '±']) || token.starts_with("+/-");
        let left_ok = if is_unit {
            !left.ends_with(char::is_alphabetic)
        } else if signed {
            !left.ends_with(char::is_alphanumeric)
                && !left.trim_end().ends_with(['.', '±', '<', '>', '≤', '≥'])
                && !left.ends_with(['+', '-', '\u{2212}'])
        } else {
            !left.ends_with(char::is_alphanumeric)
                && !left
                    .trim_end()
                    .ends_with(['-', '\u{2212}', '+', '.', '±', '–', '<', '>', '≤', '≥'])
        };
        let right_ok = if is_unit {
            !right.starts_with(char::is_alphanumeric) && !right.starts_with(['/', '%', '°'])
        } else {
            !right.starts_with(char::is_alphanumeric)
                && !right.starts_with('.')
                && !right.starts_with(['/', '%'])
        };
        if left_ok && right_ok {
            return Some(end);
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        cursor = start + step;
    }
    None
}

/// Verify that `value` appears inside `quote` (as a verbatim value or
/// as table-separated bounded number + unit tokens) with safe boundaries on
/// normalized `line`. Returns the matched byte range in `line` when contiguous,
/// or an empty span for table-separated matches.
fn match_value_on_line(
    value: &str,
    quote: &str,
    line: &str,
    quote_start: usize,
) -> Option<(usize, usize)> {
    let quote_end = quote_start + quote.len();
    let quote_slice = line.get(quote_start..quote_end)?;

    // Path A: verbatim value substring inside the quote.
    if quote_slice.contains(value) {
        let mut cursor = quote_start;
        while let Some(rel) = line.get(cursor..quote_end)?.find(value) {
            let start = cursor + rel;
            let end = start + value.len();
            let left = &line[..start];
            let right = &line[end..];
            let signed =
                value.starts_with(['+', '-', '\u{2212}', '±']) || value.starts_with("+/-");
            let left_ok = if signed {
                !left.ends_with(char::is_alphanumeric)
                    && !left.trim_end().ends_with(['.', '±', '<', '>', '≤', '≥'])
                    && !left.ends_with(['+', '-', '\u{2212}'])
            } else {
                !left.ends_with(char::is_alphanumeric)
                    && !left
                        .trim_end()
                        .ends_with(['-', '\u{2212}', '+', '.', '±', '–', '<', '>', '≤', '≥'])
            };
            let right_ok = !right.starts_with(char::is_alphanumeric)
                && !right.starts_with(['/', '%', '°']);
            if left_ok && right_ok {
                return Some((start, end));
            }
            let step = line[start..].chars().next().map_or(1, char::len_utf8);
            cursor = start + step;
        }
    }

    // Path B: table-separated value and column unit inside `quote`, e.g.
    // "Output Voltage AP2112-3.3 3.234 3.3 3.366 V" for "3.3 V", or
    // "Supply Voltage 3 30 V" for "3–30 V", or "Operating Temperature -40 85 °C" for "-40 to +85 °C".
    if let Some((low, high)) = split_range_text(value) {
        let (high_num, unit) = split_number_unit(high)?;
        if unit.is_empty() {
            return None;
        }
        let (low_num, low_unit) = split_number_unit(low)?;
        let low_clean = low_num.trim_start_matches('+');
        let high_clean = high_num.trim_start_matches('+');
        let after_low = find_bounded_token(line, low_num, quote_start, false)
            .or_else(|| find_bounded_token(line, low_clean, quote_start, false))
            .filter(|&e| e <= quote_end)?;
        let after_low_unit = if !low_unit.is_empty() {
            find_bounded_token(line, low_unit, after_low, true).filter(|&e| e <= quote_end)?
        } else {
            after_low
        };
        let after_high = find_bounded_token(line, high_num, after_low_unit, false)
            .or_else(|| find_bounded_token(line, high_clean, after_low_unit, false))
            .filter(|&e| e <= quote_end)?;
        let after_unit = find_bounded_token(line, unit, after_high, true)
            .filter(|&e| e <= quote_end)?;
        // Return an empty value span so `cited` still inspects every token inside `quote`
        // (rejecting wrong variant codes such as AP2112-1.8 inside the quote).
        return Some((after_unit, after_unit));
    }

    let (num, unit) = split_number_unit(value)?;
    if unit.is_empty() {
        return None;
    }
    let after_num = find_bounded_token(line, num, quote_start, false).filter(|&e| e <= quote_end)?;
    let after_unit = find_bounded_token(line, unit, after_num, true).filter(|&e| e <= quote_end)?;
    Some((after_unit, after_unit))
}

fn is_bare_number_token(word: &str) -> bool {
    let clean = word.trim_matches(['(', ')', ',', ';', ':', '[', ']']);
    if clean.is_empty() {
        return false;
    }
    let clean = clean.strip_suffix('%').unwrap_or(clean);
    let rest = clean
        .strip_prefix(['*', '×', '+', '-', '\u{2212}', '±'])
        .unwrap_or(clean);
    let mut digits = 0usize;
    let mut dots = 0usize;
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if ch == '.' {
            dots += 1;
        } else {
            return false;
        }
    }
    digits > 0 && dots <= 1
}

// Check boundaries on the source itself, so a truncated quote cannot
// turn -13.3 V into 3.3 V or 500 mAh into 500 mA, while supporting signed,
// ranged, condition-dependent and Min/Typ/Max table rows (including lines
// wrapped within the same paragraph).
fn cited(row: &Rating, page: &str, mpn: &str) -> bool {
    let norm_label = normalize_evidence(&row.label);
    let norm_value = normalize_evidence(&row.value);
    let norm_quote = normalize_evidence(&row.quote);
    if allowed_field(&row.field, &row.meaning, &row.kind, &row.label).is_none()
        || norm_label.is_empty()
        || row.field.trim().is_empty()
        || !norm_label.chars().any(char::is_alphabetic)
        || norm_quote.is_empty()
        || !norm_quote.contains(&norm_label)
        || norm_value.contains(&norm_label)
        || norm_label.contains(&norm_value)
        || row.value.trim() != row.value
        || row.value.contains('@')
        || !norm_value.chars().any(|c| c.is_ascii_digit())
        || !norm_value
            .chars()
            .any(|c| c.is_alphabetic() || matches!(c, '°' | 'Ω'))
    {
        return false;
    }

    let cond_numbers: Vec<String> = row
        .conditions
        .iter()
        .flat_map(|c| numeric_tokens(c))
        .collect();
    let value_numbers: Vec<String> = numeric_tokens(&norm_value);

    candidate_windows(page).iter().any(|line| {
        let Some(quote_start) = line.find(&norm_quote) else {
            return false;
        };
        let quote_end = quote_start + norm_quote.len();
        // Reject alternative choice slashes ("3.3 V / 5 V"); compound units
        // like "V/µs" have no spaces around '/'.
        if line.contains(" / ") {
            return false;
        }
        let Some((val_start, val_end)) =
            match_value_on_line(&norm_value, &norm_quote, line, quote_start)
        else {
            return false;
        };
        // Every declared condition must be supported by the source line.
        let compact_line = compact_condition(line);
        for cond in &row.conditions {
            let trimmed = cond.trim().trim_start_matches('@').trim();
            if trimmed.is_empty() {
                continue;
            }
            let compact = compact_condition(trimmed);
            if !compact_line.contains(&compact) {
                return false;
            }
        }
        // Check every word outside the matched value span:
        // - Outside `row.quote`: only `mpn` or declared condition tokens may carry digits.
        // - Inside `row.quote`: also allow matched value numbers, condition tokens, `mpn`,
        //   and bare numeric/percentage Min/Typ/Max table column siblings.
        let check_segment = |segment: &str, inside_quote: bool| -> bool {
            segment.split_whitespace().all(|word| {
                if !word.chars().any(|c| c.is_ascii_digit()) {
                    return true;
                }
                if matches_mpn(word, mpn) {
                    return true;
                }
                let word_nums = numeric_tokens(word);
                if !word_nums.is_empty()
                    && word_nums
                        .iter()
                        .all(|n| cond_numbers.iter().any(|c| c == n))
                {
                    return true;
                }
                if inside_quote {
                    if !word_nums.is_empty()
                        && word_nums
                            .iter()
                            .all(|n| value_numbers.iter().any(|v| v == n))
                    {
                        return true;
                    }
                    if is_bare_number_token(word) {
                        return true;
                    }
                }
                false
            })
        };
        let before_quote = &line[..quote_start];
        let after_quote = &line[quote_end..];
        let quote_before_val = &line[quote_start..val_start];
        let quote_after_val = &line[val_end..quote_end];

        check_segment(before_quote, false)
            && check_segment(after_quote, false)
            && check_segment(quote_before_val, true)
            && check_segment(quote_after_val, true)
    })
}

pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
) -> Vec<Request> {
    if let Some(refusal) = refusal {
        return omit(state, &refusal.message);
    }
    match what {
        "ratings-read" => {
            state.ratings.text = handle;
            ask(state, "ratings-model", Phase::PartDraft)
        }
        "ratings-cite" => {
            #[derive(Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Text {
                #[serde(rename = "/text")]
                text: String,
            }
            let Ok(page) = decoded::<Text>(view, "the ratings pages") else {
                return omit(state, "The source pages could not be read.");
            };
            let pages = crate::rules::sections(&page.text);
            let rows = core::mem::take(&mut state.ratings.rows);
            state.ratings.text.clear();
            let mut conflict_keys: Vec<(String, Vec<String>)> = Vec::new();
            for row in &rows {
                let key = (row.field.clone(), condition_key(&row.conditions));
                let row_val = compact_condition(&row.value);
                let has_conflict = rows.iter().any(|other| {
                    other.field == key.0
                        && condition_key(&other.conditions) == key.1
                        && compact_condition(&other.value) != row_val
                });
                if has_conflict && !conflict_keys.iter().any(|k| k == &key) {
                    conflict_keys.push(key);
                }
            }
            for (field, conds) in &conflict_keys {
                let mut vals: Vec<&str> = Vec::new();
                for r in &rows {
                    if r.field == *field
                        && condition_key(&r.conditions) == *conds
                        && !vals.contains(&r.value.as_str())
                    {
                        vals.push(r.value.as_str());
                    }
                }
                let scope = if conds.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", conds.join(", "))
                };
                state.flag(
                    "ratings.conflict",
                    None,
                    crate::pins::cut(format!(
                        "Conflicting ratings for {field}{scope}: {}.",
                        vals.join(" vs ")
                    )),
                );
            }
            let mut kept_keys: Vec<(String, Vec<String>)> = Vec::new();
            let mut omitted_any = !conflict_keys.is_empty();
            for row in &rows {
                let key = (row.field.clone(), condition_key(&row.conditions));
                if conflict_keys.iter().any(|k| k == &key) {
                    continue;
                }
                if kept_keys.iter().any(|k| k == &key) {
                    continue;
                }
                if state.pages.ratings.contains(&row.page)
                    && pages
                        .get(&row.page)
                        .is_some_and(|p| cited(row, p, &state.mpn))
                {
                    kept_keys.push(key);
                    state.ratings.rows.push(row.clone());
                } else {
                    omitted_any = true;
                }
            }
            if state.ratings.rows.is_empty() {
                let why = if conflict_keys.is_empty() {
                    "No unique rating passed the printed evidence check."
                } else {
                    "Conflicting ratings for the same operating conditions were omitted."
                };
                return omit(state, why);
            }
            if omitted_any {
                state.flag(
                    "ratings.incomplete",
                    None,
                    "Some ratings were ambiguous or lacked printed evidence and were omitted."
                        .into(),
                );
            }
            ask(state, "ratings-check", Phase::PartDraft)
        }
        "ratings-check" => {
            let decisions = state
                .ratings
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let loc = if !row.location.trim().is_empty() {
                        row.location.trim()
                    } else {
                        row.label.trim()
                    };
                    let cond_suffix = if row.conditions.is_empty() {
                        String::new()
                    } else {
                        format!(" @ {}", row.conditions.join(", "))
                    };
                    let mut d = decision(
                        &format!("part.rating.{}", i + 1),
                        "part.rating",
                        crate::pins::cut(format!("What is the {} for {}?", row.field, state.mpn)),
                        answer(
                            &row.value,
                            "model",
                            format!(
                                "{} ({}){} on page {}",
                                row.label, row.meaning, cond_suffix, row.page
                            ),
                            vec![verified("printed-on-page", true, "")],
                            Confidence::Medium,
                        ),
                        Status::Settled,
                    );
                    d.candidates.push(Candidate {
                        title: format!("{} {}", row.field, row.value),
                        evidence: vec![Evidence {
                            source: Source::Document,
                            reference: state.pages.document.clone(),
                            page: row.page,
                            location: loc.into(),
                            quote: row.quote.clone(),
                        }],
                        value: row.value.clone(),
                    });
                    d
                })
                .collect();
            let mut requests = vec![Request::Record { decisions }];
            requests.extend(ask(state, "pub-part", Phase::PartDraft));
            requests
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        field: &str,
        meaning: &str,
        value: &str,
        label: &str,
        page: u32,
        quote: &str,
    ) -> Rating {
        Rating {
            field: field.into(),
            meaning: meaning.into(),
            value: value.into(),
            label: label.into(),
            page,
            quote: quote.into(),
            location: String::new(),
            kind: String::new(),
            conditions: Vec::new(),
        }
    }

    #[test]
    fn exact_printed_value_and_label_required() {
        let base = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output",
            2,
            "Output 3.3 V",
        );
        assert!(cited(&base, "EXR-6 Fixed Output 3.3 V", "EXR-6"));
        let mut wrong = base.clone();
        wrong.meaning = "minimum_rating".into();
        assert!(!cited(&wrong, "EXR-6 Fixed Output 3.3 V", "EXR-6"));
        for bad in [
            "EXR-5 Output 3.3 V",
            "Output 3.3 V at 20 °C",
            "Output 3.3 V / 5 V",
            "1.5 V Output 3.3 V",
            "Output 13.3 V",
            "Output 3.3 Vpp",
            "Output 3.3 mV",
            "Input 3.3 V",
        ] {
            assert!(!cited(&base, bad, "EXR-6"), "expected reject: {bad}");
        }
        let negative = Rating {
            quote: "Output − 3.3 V".into(),
            ..base
        };
        assert!(!cited(&negative, "Output − 3.3 V", "EXR-6"));
    }

    #[test]
    fn supports_signed_ranged_table_and_conditioned_specs() {
        // Signed symmetric bidirectional current (±200 mA) on limits page.
        let mut signed = row(
            "Output current",
            "minimum_rating",
            "±200 mA",
            "Output current",
            4,
            "Output current ±200 mA",
        );
        signed.location = "§5.3".into();
        signed.kind = "capability".into();
        assert!(cited(&signed, "IO Output current ±200 mA", "NE555P"));

        // Reject current limit filed under Rated current.
        let mut misclassified = row(
            "Rated current",
            "minimum_rating",
            "650 mA",
            "Short-circuit current limit",
            8,
            "Short-circuit current limit 650 mA",
        );
        assert!(!cited(
            &misclassified,
            "Short-circuit current limit 650 mA",
            "AP2112K-3.3TRG1"
        ));
        misclassified.field = "Current limit".into();
        misclassified.kind = "limit".into();
        assert!(cited(
            &misclassified,
            "Short-circuit current limit 650 mA",
            "AP2112K-3.3TRG1"
        ));

        // Table row with Min / Typ / Max + conditions + variant prefix.
        let mut fixed_vout = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output Voltage",
            8,
            "Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V",
        );
        fixed_vout.conditions = vec!["VIN = 4.3 V".into(), "IOUT = 10 mA".into()];
        assert!(cited(
            &fixed_vout,
            "VOUT Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V",
            "AP2112K-3.3TRG1"
        ));
        // Wrong variant on the line must still be rejected.
        let mut wrong_variant = fixed_vout.clone();
        wrong_variant.quote =
            "Output Voltage AP2112-1.8 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V".into();
        assert!(!cited(
            &wrong_variant,
            "VOUT Output Voltage AP2112-1.8 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V",
            "AP2112K-3.3TRG1"
        ));

        // Ranged supply & ambient temperature + typical GBW & compound slew rate.
        let supply = row(
            "Supply voltage",
            "minimum_rating",
            "3–30 V",
            "Supply voltage",
            5,
            "Supply voltage 3 30 V",
        );
        assert!(cited(&supply, "VCC Supply voltage 3 30 V", "LM358DR"));

        let temp = row(
            "Operating temperature",
            "minimum_rating",
            "0–70 °C",
            "Operating free-air temperature",
            5,
            "Operating free-air temperature 0 70 °C",
        );
        assert!(cited(
            &temp,
            "TA Operating free-air temperature 0 70 °C",
            "LM358DR"
        ));

        let mut slew = row(
            "Slew rate",
            "typical",
            "0.3 V/µs",
            "Slew rate",
            10,
            "Slew rate TA = 25 °C 0.3 V/µs",
        );
        slew.conditions = vec!["TA = 25 °C".into()];
        assert!(cited(&slew, "SR Slew rate TA = 25 °C 0.3 V/µs", "LM358DR"));
    }

    #[test]
    fn cite_filename_without_local_paths_or_query_strings() {
        assert_eq!(title("C:\\Private\\EX.pdf"), "EX.pdf");
        assert_eq!(title("/home/local/EX.pdf?token=private"), "EX.pdf");
    }

    #[test]
    fn only_a_cited_and_validated_quantity_reaches_the_part() -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("EXR-6")?;
        state.open.clear();
        state.pages.document = "EXR.pdf".into();
        state.pages.ratings = vec![2];
        state.mpn = "EXR-6".into();
        state.manufacturer = "Exemplar".into();
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc1".into(),
            cut: false,
            revision: None,
            refusal: None,
        };
        let request = start(&mut state);
        let [Request::Call { id, entry, .. }] = request.as_slice() else {
            return Err("missing pages request".into());
        };
        assert_eq!(entry, "assist.document_text");
        let (state, request) = step(Some(state), reply(*id, "{}"))?;
        let [Request::Model { id, prompt, .. }] = request.as_slice() else {
            return Err("missing model request".into());
        };
        assert_eq!(prompt, "ratings");
        let (state, request) = step(
            Some(state),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"ratings":[{"field":"Rated current","label":"Continuous","meaning":"minimum_rating","page":2,"quote":"Continuous 500 mA","value":"500 mA"},{"field":"Rated voltage","label":"Supply","meaning":"minimum_rating","page":2,"quote":"Supply 5 V","value":"5 V"}]}"#
                        .into(),
                ],
                handles: vec!["answer".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = request.as_slice() else {
            return Err("missing evidence request".into());
        };
        let (state, request) = step(
            Some(state),
            reply(
                *id,
                r#"{"/text":"=== page 2 ===\nContinuous 500 mA\nSupply 15 V"}"#,
            ),
        )?;
        let [
            Request::Call {
                id,
                params,
                dry_run: true,
                ..
            },
        ] = request.as_slice()
        else {
            return Err("missing engine check".into());
        };
        assert!(params.contains("500 mA") && !params.contains("Rated voltage"));
        assert!(params.contains(r#""citation""#) && params.contains(r#""page":2"#));
        let (_, actual) = step(Some(state), reply(*id, "{}"))?;
        let [
            Request::Record { decisions },
            Request::Call {
                params: write,
                entry,
                dry_run: false,
                ..
            },
        ] = actual.as_slice()
        else {
            return Err("missing Part write".into());
        };
        assert_eq!(entry, "library.draft_part");
        assert_eq!(params, write);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].candidates[0].evidence[0].page, 2);
        Ok(())
    }

    #[test]
    fn reference_survives_without_ratings() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.pages.document = "EXR.pdf".into();
        let request = start(&mut state);
        let [
            Request::Call {
                params,
                entry,
                dry_run: false,
                ..
            },
        ] = request.as_slice()
        else {
            return Err("missing Part write".into());
        };
        assert_eq!(entry, "library.draft_part");
        assert!(params.contains(r#""title":"EXR.pdf""#));
        assert!(params.contains(r#""ratings":[]"#));
        Ok(())
    }

    #[test]
    fn multiple_conditioned_specs_for_same_field_are_both_preserved() -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("W25Q128JVSIQ")?;
        state.open.clear();
        state.pages.document = "W25Q128JV.pdf".into();
        state.pages.ratings = vec![61];
        state.mpn = "W25Q128JVSIQ".into();
        state.manufacturer = "Winbond".into();
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc61".into(),
            cut: false,
            revision: None,
            refusal: None,
        };
        let reqs = start(&mut state);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("missing pages request".into());
        };
        let (state, reqs) = step(Some(state), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("missing model request".into());
        };
        let (state, reqs) = step(
            Some(state),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"ratings":[{"field":"Frequency","meaning":"maximum_limit","kind":"limit","page":61,"location":"9.2","label":"FR","value":"133 MHz","conditions":["VCC = 3.0–3.6 V"],"quote":"FR = 133 MHz VCC = 3.0–3.6 V"},{"field":"Frequency","meaning":"maximum_limit","kind":"limit","page":61,"location":"9.2","label":"FR","value":"104 MHz","conditions":["VCC = 2.7–3.0 V"],"quote":"FR = 104 MHz VCC = 2.7–3.0 V"}]}"#
                        .into(),
                ],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("missing cite request".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply(
                *id,
                r#"{"/text":"=== page 61 ===\nFR = 133 MHz VCC = 3.0–3.6 V\nFR = 104 MHz VCC = 2.7–3.0 V"}"#,
            ),
        )?;
        let [
            Request::Call {
                params,
                dry_run: true,
                ..
            },
        ] = reqs.as_slice()
        else {
            return Err(format!("expected dry_run draft_part, got {reqs:?}"));
        };
        assert!(params.contains("133 MHz") && params.contains("104 MHz"), "{params}");
        assert!(
            !state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.omitted" || n.code == "ratings.incomplete" || n.code == "ratings.conflict"),
            "{:?}",
            state.review_notes
        );
        Ok(())
    }

    #[test]
    fn conflicting_unconditioned_specs_keep_conflict_visible() -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("W25Q128JVSIQ")?;
        state.open.clear();
        state.pages.document = "W25Q128JV.pdf".into();
        state.pages.ratings = vec![61];
        state.mpn = "W25Q128JVSIQ".into();
        state.manufacturer = "Winbond".into();
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc61".into(),
            cut: false,
            revision: None,
            refusal: None,
        };
        let reqs = start(&mut state);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("missing pages request".into());
        };
        let (state, reqs) = step(Some(state), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("missing model request".into());
        };
        let (state, reqs) = step(
            Some(state),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"ratings":[{"field":"Frequency","meaning":"maximum_limit","kind":"limit","page":61,"location":"9.2","label":"FR","value":"133 MHz","conditions":[],"quote":"FR = 133 MHz"},{"field":"Frequency","meaning":"maximum_limit","kind":"limit","page":61,"location":"9.2","label":"FR","value":"104 MHz","conditions":[],"quote":"FR = 104 MHz"}]}"#
                        .into(),
                ],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("missing cite request".into());
        };
        let (state, reqs) = step(
            Some(state),
            reply(
                *id,
                r#"{"/text":"=== page 61 ===\nFR = 133 MHz\nFR = 104 MHz"}"#,
            ),
        )?;
        let [
            Request::Call {
                entry,
                params,
                dry_run: false,
                ..
            },
        ] = reqs.as_slice()
        else {
            return Err(format!("expected omitted draft_part write, got {reqs:?}"));
        };
        assert_eq!(entry, "library.draft_part");
        assert!(params.contains(r#""ratings":[]"#), "{params}");
        assert!(
            state.review_notes.iter().any(|n| n.code == "ratings.conflict"),
            "expected ratings.conflict flag: {:?}",
            state.review_notes
        );
        assert!(
            state.review_notes.iter().any(|n| n.code == "ratings.omitted"),
            "expected ratings.omitted flag: {:?}",
            state.review_notes
        );
        Ok(())
    }

    #[test]
    fn split_line_value_unit_and_whitespace_match_without_bridging_paragraphs() {
        // Value and unit split across adjacent lines ("3.3\nV").
        let vout = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output Voltage",
            8,
            "Output Voltage 3.3 V",
        );
        assert!(cited(&vout, "EXR-6 Output Voltage 3.3\nV", "EXR-6"));
        // Extra internal spaces in the source page vs single space in the quote.
        assert!(cited(&vout, "EXR-6 Output  Voltage   3.3  V", "EXR-6"));
        // Wrapped 3-line table row with percentage Min/Max bounds (AP2112 p8 style).
        let mut wrapped_table = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output Voltage",
            8,
            "VOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT *98.5% 3.3 VOUT *101.5% V",
        );
        wrapped_table.conditions = vec!["VIN = 4.3V".into(), "1mA ≤ IOUT ≤ 30mA".into()];
        assert!(cited(
            &wrapped_table,
            "VOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT\n*98.5% 3.3 VOUT\n*101.5% V",
            "AP2112K-3.3TRG1"
        ));

        // Temperature range & unit split across adjacent lines ("−40 to 65\n°C").
        let temp = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 65 °C",
            "Ambient temperature",
            3,
            "Ambient temperature −40 to 65 °C",
        );
        assert!(cited(&temp, "Ambient temperature −40 to 65\n°C", "EXR-6"));

        // Must NOT bridge across blank-line paragraph breaks (\n\n).
        assert!(!cited(&vout, "EXR-6 Output Voltage 3.3\n\nV", "EXR-6"));
        assert!(!cited(
            &vout,
            "EXR-6 Output Voltage 3.3\n\nInput 5 V",
            "EXR-6"
        ));
    }
}
