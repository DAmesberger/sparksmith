//! Before drafting the Part, bind each rated specification to a printed passage.
//! The engine dry run resolves the actual field revisions, units, signed values,
//! ranges, conditions and bounds.
use crate::{Phase, State, answer, ask, decision, decoded, json, text_map, verified};
use alloc::collections::BTreeMap;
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
    #[serde(default, skip_serializing_if = "crate::is_false")]
    probing: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    probe_queue: Vec<Rating>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    probe_kept: Vec<Rating>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    probe_rejected: Vec<String>,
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

pub(crate) const fn is_private_use(ch: char) -> bool {
    matches!(
        ch,
        '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}'
    )
}

pub(crate) fn has_private_use(text: &str) -> bool {
    text.chars().any(is_private_use)
}

fn row_has_private_use(row: &Rating) -> bool {
    has_private_use(&row.field)
        || has_private_use(&row.label)
        || has_private_use(&row.location)
        || has_private_use(&row.value)
        || has_private_use(&row.quote)
        || row.conditions.iter().any(|c| has_private_use(c))
}

fn has_disallowed_control(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

fn collapse_inline_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub fn draft_params(state: &State) -> String {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct DraftPart<'a> {
        component: u64,
        manufacturer: &'a str,
        mpn: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        package_code: Option<&'a str>,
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
    struct Citation {
        page: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quote: Option<String>,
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
        conditions: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        citation: Option<Citation>,
    }
    let title = title(&state.pages.document);
    let description = {
        let trimmed = state.description.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    };
    let package_code = if state.code_none {
        None
    } else {
        let trimmed = state.code.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    };
    json(&DraftPart {
        component: state.root_id,
        manufacturer: &state.manufacturer,
        mpn: &state.mpn,
        description,
        package_code,
        datasheet: valid_title(&state.pages.document).then(|| Sheet {
            title,
            ratings: state
                .ratings
                .rows
                .iter()
                .map(|r| {
                    let kind = allowed_field(&r.field, &r.meaning, &r.kind, &r.label);
                    let loc_raw = if !r.location.trim().is_empty() {
                        r.location.as_str()
                    } else {
                        r.label.as_str()
                    };
                    let loc_clean = collapse_inline_whitespace(loc_raw);
                    let location = (!loc_clean.is_empty()).then_some(loc_clean);
                    let quote_clean = collapse_inline_whitespace(&r.quote);
                    let quote = (!quote_clean.is_empty()).then_some(quote_clean);
                    Spec {
                        field: &r.field,
                        meaning: &r.meaning,
                        value: &r.value,
                        kind,
                        conditions: r
                            .conditions
                            .iter()
                            .map(|c| collapse_inline_whitespace(c))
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
    state.flag("ratings.omitted", None, format!("Ratings omitted. {why}"));
    ask(state, "pub-part", Phase::PartDraft)
}

fn flag_ratings_incomplete(state: &mut State, message: String) {
    if let Some(existing) = state
        .review_notes
        .iter_mut()
        .find(|n| n.code == "ratings.incomplete" && n.pin.is_none())
    {
        existing.message = crate::cut_to(&format!("{} {message}", existing.message), 384);
    } else {
        state.flag("ratings.incomplete", None, message);
    }
}

pub fn modelled(state: &mut State, answers: &[String], _said: String) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Read {
        ratings: Vec<Rating>,
        #[serde(default)]
        description: Option<String>,
    }
    let Some(read) = answers
        .first()
        .and_then(|s| decoded::<Read>(s, "the ratings").ok())
    else {
        return omit(state, "The model response could not be read.");
    };
    if let Some(desc) = read
        .description
        .as_deref()
        .filter(|d| !has_private_use(d))
        .and_then(crate::clean_description)
    {
        state.description = desc;
    }
    if read.ratings.is_empty() {
        return omit(state, "No unambiguous specifications were found.");
    }
    let mut dropped_pua: Vec<String> = Vec::new();
    let mut clean_ratings: Vec<Rating> = Vec::with_capacity(read.ratings.len());
    for row in read.ratings {
        if row_has_private_use(&row) {
            let label = if !row.field.trim().is_empty() {
                row.field.trim().to_string()
            } else if !row.label.trim().is_empty() {
                row.label.trim().to_string()
            } else {
                "rating".to_string()
            };
            dropped_pua.push(label);
        } else {
            clean_ratings.push(row);
        }
    }
    if !dropped_pua.is_empty() {
        if clean_ratings.is_empty() {
            return omit(
                state,
                "All ratings contained unreadable private-use font characters and were refused.",
            );
        }
        state.flag(
            "ratings.incomplete",
            None,
            format!(
                "Dropped {} rating(s) containing unreadable private-use font characters ({}); kept {} valid rating(s).",
                dropped_pua.len(),
                dropped_pua.join(", "),
                clean_ratings.len()
            ),
        );
    }
    let read_ratings = clean_ratings;
    if read_ratings.len() > 16
        || read_ratings.iter().any(|r| {
            r.field.len() > 64
                || r.label.len() > 64
                || r.location.len() > 128
                || r.value.len() > 64
                || r.quote.len() > 256
                || r.conditions.len() > 8
                || has_disallowed_control(&r.field)
                || has_disallowed_control(&r.label)
                || has_disallowed_control(&r.location)
                || r.value.chars().any(char::is_control)
                || has_disallowed_control(&r.quote)
                || r.conditions
                    .iter()
                    .any(|c| c.len() > 128 || has_disallowed_control(c))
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
    state.ratings.rows = read_ratings
        .into_iter()
        .map(|mut r| {
            r.label = collapse_inline_whitespace(&r.label);
            r.location = collapse_inline_whitespace(&r.location);
            r.quote = collapse_inline_whitespace(&r.quote);
            r.conditions = r
                .conditions
                .into_iter()
                .map(|c| collapse_inline_whitespace(&c))
                .filter(|c| !c.is_empty())
                .collect();
            r
        })
        .collect();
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
            return (!a.trim().is_empty() && !b.trim().is_empty()).then_some((a.trim(), b.trim()));
        }
    }
    None
}

/// Split a single printed number + unit token (e.g. `3.3 V`, `±200 mA`, `0.3 V/µs`, `-40 °C`).
fn split_number_unit(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let mut idx = 0;
    if let Some(first) = trimmed.chars().next()
        && matches!(
            first,
            '+' | '-' | '\u{2212}' | '\u{2013}' | '\u{2012}' | '±'
        )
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

/// Whether `token` is a wildcard family code (`x`/`X` matching any single ASCII
/// alphanumeric char, e.g. `TL43xxI` matching prefix `TL431BI` of `TL431BIDBZR`)
/// with at least 4 fixed characters including both letters and digits.
fn matches_wildcard_family(token: &str, mpn: &str) -> bool {
    let clean = token.trim_matches(['(', ')', ':', ',', ';', '[', ']', '.']);
    if clean.is_empty()
        || mpn.is_empty()
        || clean.len() > mpn.len()
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return false;
    }
    let mut fixed = 0usize;
    let mut wildcards = 0usize;
    let mut has_letter = false;
    let mut has_digit = false;
    for (tc, mc) in clean.bytes().zip(mpn.bytes()) {
        if tc == b'x' || tc == b'X' {
            if !mc.is_ascii_alphanumeric() {
                return false;
            }
            if tc == b'x' || !mc.eq_ignore_ascii_case(&b'X') {
                wildcards += 1;
            } else {
                fixed += 1;
                has_letter = true;
            }
        } else if tc.eq_ignore_ascii_case(&mc) {
            if tc.is_ascii_alphabetic() {
                fixed += 1;
                has_letter = true;
            } else if tc.is_ascii_digit() {
                fixed += 1;
                has_digit = true;
            }
        } else {
            return false;
        }
    }
    wildcards > 0 && fixed >= 4 && has_letter && has_digit
}

/// True when `token` is a competing wildcard grade/family code for `mpn`
/// (shares at least 4 fixed letters+digits and at least one matched wildcard
/// position before diverging on a fixed grade character, e.g. `TL43xxI` vs
/// `TL431BCDBZR` or `TL43xxC`/`TL43xxQ` vs `TL431BIDBZR`).
fn is_competing_wildcard_family(token: &str, mpn: &str) -> bool {
    let clean = token.trim_matches(['(', ')', ':', ',', ';', '[', ']', '.']);
    if clean.is_empty()
        || mpn.is_empty()
        || clean.len() > mpn.len()
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || matches_mpn(clean, mpn)
    {
        return false;
    }
    let mut fixed_prefix = 0usize;
    let mut has_letter = false;
    let mut has_digit = false;
    let mut has_wildcard = false;
    for (tc, mc) in clean.bytes().zip(mpn.bytes()) {
        if tc == b'x' || tc == b'X' {
            if !mc.is_ascii_alphanumeric() {
                break;
            }
            if tc == b'x' || !mc.eq_ignore_ascii_case(&b'X') {
                has_wildcard = true;
            } else {
                fixed_prefix += 1;
                has_letter = true;
            }
        } else if tc.eq_ignore_ascii_case(&mc) {
            if tc.is_ascii_alphabetic() {
                fixed_prefix += 1;
                has_letter = true;
            } else if tc.is_ascii_digit() {
                fixed_prefix += 1;
                has_digit = true;
            }
        } else {
            return has_wildcard && fixed_prefix >= 4 && has_letter && has_digit;
        }
    }
    false
}

fn segment_prefix_matches(t: &str, m: &str) -> bool {
    if t.is_empty() {
        return false;
    }
    if let Some(rest) = m.strip_prefix(t) {
        if t.as_bytes().last().is_some_and(u8::is_ascii_digit) {
            let next = rest.as_bytes().first().copied();
            if next.is_some_and(|b| b.is_ascii_digit())
                || (next == Some(b'.') && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
            {
                return false;
            }
        }
        return true;
    }
    matches_wildcard_family(t, m)
}

fn matches_mpn_plain(clean: &str, mpn: &str) -> bool {
    if clean.is_empty() || mpn.is_empty() {
        return false;
    }
    if clean == mpn {
        return true;
    }
    if clean.len() >= 4 && mpn.starts_with(clean) {
        return true;
    }
    if matches_wildcard_family(clean, mpn) {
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
            .all(|(t, m)| segment_prefix_matches(t, m))
    {
        return true;
    }
    false
}

/// Whether `token` matches `mpn` or is a variant-preserving prefix/family code
/// of `mpn` (e.g. `AP2112-3.3` for `AP2112K-3.3TRG1`, `TL43xxI` for
/// `TL431BIDBZR`, `MCP7383X-2` for `MCP73831T-2ACI/OT`, `B240/A` for
/// `B240-13-F` / `B240A-13-F`, `B520C/B530C/B540C` for `B540C-13-F-N`, while
/// rejecting `EXR-5` for `EXR-6`, `MCP7383X-3` for `MCP73831T-2ACI/OT`, `-2`
/// for `-20`, `B240/A` for `B240B-13-F`, and `AP2112-1.8` for
/// `AP2112K-3.3TRG1`).
fn matches_mpn(token: &str, mpn: &str) -> bool {
    let clean = token.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
    if clean.is_empty() || mpn.is_empty() {
        return false;
    }
    if matches_mpn_plain(clean, mpn) {
        return true;
    }
    if clean.contains('/') {
        // 1. Shorthand `PREFIX/SUFFIX` (e.g. `B240/A` -> `B240` or `B240A*`)
        //    when PREFIX has >= 3 chars (letter + digit) and SUFFIX is 1-2
        //    uppercase ASCII letters.
        if let Some((prefix, suffix)) = clean.split_once('/')
            && !suffix.contains('/')
            && prefix.len() >= 3
            && prefix.bytes().any(|b| b.is_ascii_alphabetic())
            && prefix.bytes().any(|b| b.is_ascii_digit())
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && (1..=2).contains(&suffix.len())
            && suffix.bytes().all(|b| b.is_ascii_uppercase())
        {
            if mpn == prefix
                || mpn
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with(['-', '/']))
            {
                return true;
            }
            let combined = format!("{prefix}{suffix}");
            if matches_mpn_plain(&combined, mpn) {
                return true;
            }
        }
        // 2. Slash-separated full part lists (e.g. `B520C/B530C/B540C`).
        let parts: Vec<&str> = clean.split('/').collect();
        if parts.len() >= 2
            && parts.iter().all(|p| {
                p.len() >= 4
                    && p.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                    && p.bytes().any(|b| b.is_ascii_digit())
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            })
            && parts.iter().any(|p| matches_mpn_plain(p, mpn))
        {
            return true;
        }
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
                } else if bytes[i] == b'.'
                    && !saw_dot
                    && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
                {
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

/// Normalize spaces and Unicode minus/en-dash/figure-dash for matching condition expressions against a source line.
fn compact_condition(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| {
            if matches!(c, '\u{2212}' | '\u{2013}' | '\u{2012}') {
                '-'
            } else {
                c
            }
        })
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

/// Push one whitespace-delimited token into `out`, normalizing Unicode minus
/// (`−`), en-dash (`–`), and figure-dash (`‒`) to ASCII `-` when used as a
/// unary negative sign directly preceding an ASCII digit (e.g. `−40` -> `-40`,
/// `–40` -> `-40`, `–40–85` -> `-40–85`), while preserving infix range dashes
/// (`3.0–3.6`) and standalone mathematical minus signs (`Output − 3.3 V`).
fn push_normalized_word(out: &mut String, word: &str) {
    let mut chars = word.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(ch) = chars.next() {
        let is_unary_dash = matches!(ch, '\u{2212}' | '\u{2013}' | '\u{2012}')
            && chars.peek().is_some_and(char::is_ascii_digit)
            && prev
                .is_none_or(|p| !p.is_alphanumeric() && !matches!(p, ')' | ']' | '}' | '%' | '°'));
        let normalized = if is_unary_dash { '-' } else { ch };
        out.push(normalized);
        prev = Some(ch);
    }
}

/// Collapse runs of whitespace (spaces, tabs, single line breaks, NBSP) to a
/// single ASCII space and normalize Unicode minus (`−`) and unary en/figure
/// dashes (`–`, `‒`) before digits to ASCII `-`.
fn normalize_evidence(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        push_normalized_word(&mut out, word);
    }
    out
}

struct NormalizedParagraph {
    /// `(0-based line index in raw_lines, normalized line text)`.
    lines: Vec<(usize, String)>,
    /// All `lines` joined with single ASCII spaces for O(1) paragraph pre-filtering.
    joined: String,
}

struct NormalizedPage<'a> {
    raw_lines: Vec<&'a str>,
    paragraphs: Vec<NormalizedParagraph>,
}

impl<'a> NormalizedPage<'a> {
    fn new(page: &'a str) -> Self {
        let raw_lines: Vec<&'a str> = page.lines().collect();
        let mut paragraphs: Vec<NormalizedParagraph> = Vec::new();
        let mut current: Vec<(usize, String)> = Vec::new();
        let flush = |current: &mut Vec<(usize, String)>, out: &mut Vec<NormalizedParagraph>| {
            if current.is_empty() {
                return;
            }
            let lines = core::mem::take(current);
            let cap: usize = lines.iter().map(|(_, s)| s.len() + 1).sum();
            let mut joined = String::with_capacity(cap);
            for (_, norm) in &lines {
                if !joined.is_empty() {
                    joined.push(' ');
                }
                joined.push_str(norm);
            }
            out.push(NormalizedParagraph { lines, joined });
        };
        for (line_idx, &raw) in raw_lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                flush(&mut current, &mut paragraphs);
            } else {
                current.push((line_idx, normalize_evidence(trimmed)));
            }
        }
        flush(&mut current, &mut paragraphs);
        Self {
            raw_lines,
            paragraphs,
        }
    }
}

/// Reused scratch buffer for streaming candidate windows lazily without
/// allocating hundreds of cloned `String`/`Vec` windows per page.
struct WindowBuf {
    text: String,
    /// `(byte_offset_in_text, 0-based line index in raw_lines)` for each line
    /// appended into `text`.
    line_starts: Vec<(usize, usize)>,
}

/// Maximum number of lines combined into one intra-paragraph table-row window.
const MAX_WINDOW_LINES: usize = 10;

/// Maximum normalized byte length of a multi-line intra-paragraph window.
const MAX_WINDOW_CHARS: usize = 384;

/// Outcome of evaluating one candidate window inside a `start` run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowVerdict {
    /// Window matched and passed every check.
    Pass,
    /// Window did not match yet (or failed a condition that extending `offset`
    /// with subsequent lines could still satisfy).
    Continue,
    /// Window already contains `norm_quote`, and extending `offset` with more
    /// trailing lines cannot cure the failure; break the inner `offset` loop.
    BreakRun,
}

/// Exact fixed-point decimal (`value * 10^9`), avoiding all floating-point
/// instructions in the deterministic integer-only WASM plugin profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Decimal(i128);

const DECIMAL_SCALE_DIGITS: usize = 9;

/// Parse a plain numeric table value (optional leading `+`/`-`/`−`/`–`/`‒`
/// followed by ASCII digits and at most one decimal point) into an exact
/// fixed-point [`Decimal`]. Rejects parenthesized footnotes like `(1)`,
/// percentages like `*98.5%`, and tokens with attached units.
fn parse_bare_decimal(token: &str) -> Option<Decimal> {
    let mut s = token.trim();
    if s.is_empty() {
        return None;
    }
    let neg = if let Some(rest) = s.strip_prefix(['-', '\u{2212}', '\u{2013}', '\u{2012}']) {
        s = rest;
        true
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
        false
    } else {
        false
    };
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if frac_part.contains('.') || (int_part.is_empty() && frac_part.is_empty()) {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if frac_part.len() > DECIMAL_SCALE_DIGITS {
        return None;
    }
    let mut mag: i128 = 0;
    for b in int_part.bytes() {
        mag = mag.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
    }
    for b in frac_part.bytes() {
        mag = mag.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
    }
    for _ in frac_part.len()..DECIMAL_SCALE_DIGITS {
        mag = mag.checked_mul(10)?;
    }
    let signed = if neg { mag.checked_neg()? } else { mag };
    Some(Decimal(signed))
}

/// Parse a continuous range value (e.g. `1.62–3.63 V`, `-40 to +85 °C`,
/// `2–6 V`) into `(min, max, unit)`.
fn parse_range_endpoints(value: &str) -> Option<(Decimal, Decimal, &str)> {
    let (low, high) = split_range_text(value)?;
    let (low_num, low_unit) = split_number_unit(low)?;
    let (high_num, high_unit) = split_number_unit(high)?;
    if high_unit.is_empty() || (!low_unit.is_empty() && low_unit != high_unit) {
        return None;
    }
    let lo = parse_bare_decimal(low_num)?;
    let hi = parse_bare_decimal(high_num)?;
    (lo < hi).then_some((lo, hi, high_unit))
}

/// Allow spaced slash alternatives (`"1.8 / 3.3"`) ONLY when the claimed value
/// is a continuous `[min, max]` range and EVERY token adjacent to `" / "` on
/// `line` is a plain bare number strictly inside `(min, max)` (e.g. a `Typ`
/// column listing nominal operating rails inside continuous `[Min, Max]`
/// bounds, such as `IOVDD 1.62 1.8 / 3.3 3.63 V` for `1.62–3.63 V`).
///
/// Single/nominal values, non-numeric slash alternatives (`"3.3 V / 5 V"`),
/// and ranges whose endpoints touch or lie inside a slashed group stay strictly
/// rejected.
fn slash_alternatives_within_range(norm_value: &str, line: &str) -> bool {
    let Some((lo, hi, _)) = parse_range_endpoints(norm_value) else {
        return false;
    };
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut saw_slash = false;
    for (i, &tok) in tokens.iter().enumerate() {
        if tok != "/" {
            continue;
        }
        saw_slash = true;
        let (Some(left), Some(right)) = (
            i.checked_sub(1).and_then(|idx| tokens.get(idx)),
            tokens.get(i + 1),
        ) else {
            return false;
        };
        let (Some(lv), Some(rv)) = (parse_bare_decimal(left), parse_bare_decimal(right)) else {
            return false;
        };
        if !(lo < lv && lv < hi && lo < rv && rv < hi) {
            return false;
        }
    }
    saw_slash
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VariantColumns {
    Single,
    MultiVariant {
        total: usize,
        target: usize,
        shared_prefix_groups: usize,
    },
    ConditionGroups {
        total: usize,
    },
    AmbiguousMultiVariant {
        total: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColumnLayout {
    variants: VariantColumns,
    has_min_max_header: bool,
    has_typ_header: bool,
    header_line: Option<usize>,
}

/// Strip trailing parenthesized/bracketed numeric footnote markers (e.g. `(2)`,
/// `(1,2)`, `[1]`) and dagger/superscript footnote symbols (`†`, `‡`, `*`, `¹`,
/// `²`, ...) from a table header token without removing standalone `(2)` tokens.
fn strip_trailing_footnote(mut s: &str) -> &str {
    loop {
        let before = s;
        for (open_ch, close_ch) in [('(', ')'), ('[', ']')] {
            if let Some(open) = s.rfind(open_ch)
                && open > 0
                && s.ends_with(close_ch)
            {
                let inner = &s[open + 1..s.len() - 1];
                if !inner.is_empty()
                    && inner.len() <= 4
                    && inner
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b',' | b'-' | b' '))
                    && inner.bytes().any(|b| b.is_ascii_digit())
                {
                    s = &s[..open];
                }
            }
        }
        s = s.trim_end_matches(|c: char| {
            matches!(
                c,
                '†' | '‡'
                    | '*'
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
        });
        if s == before {
            break;
        }
    }
    s
}

fn is_variant_header_token(tok: &str) -> bool {
    let clean = tok.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
    if clean.len() < 4
        || !clean
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        || !clean.chars().any(|c| c.is_ascii_digit())
    {
        return false;
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'/' | b'.' | b'_'))
    {
        return false;
    }
    let lower = clean.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "vcc1"
            | "vcc2"
            | "vdd1"
            | "vdd2"
            | "vddio2"
            | "vin1"
            | "vin2"
            | "vout1"
            | "vout2"
            | "vbus1"
            | "vbus2"
            | "rs232"
            | "rs485"
    )
}

/// Group comma-chained variant tokens on a table super-header line
/// (e.g. `B220/A, B230/A, B240/A  B250/A, B260/A` -> 2 groups,
/// `SN54HC595  SN74HC595` -> 2 groups). Also returns the token index of the
/// first variant token so callers can inspect any leading condition prefix
/// (e.g. `TA = 25°C` before `SN54HC688 SN74HC688`).
fn parse_header_variant_groups<'a>(tokens: &[&'a str]) -> (Vec<Vec<&'a str>>, Option<usize>) {
    let mut groups: Vec<Vec<&'a str>> = Vec::new();
    let mut first_idx = None;
    let mut chain_next = false;
    for (i, &raw) in tokens.iter().enumerate() {
        if raw == "," {
            if !groups.is_empty() {
                chain_next = true;
            }
            continue;
        }
        let trailing_comma = raw.ends_with(',');
        let clean = strip_trailing_footnote(raw.trim_matches([',', ':', ';']));
        if is_variant_header_token(clean) {
            if first_idx.is_none() {
                first_idx = Some(i);
            }
            if chain_next && let Some(last) = groups.last_mut() {
                last.push(clean);
            } else {
                groups.push(vec![clean]);
            }
            chain_next = trailing_comma;
        } else {
            chain_next = false;
        }
    }
    (groups, first_idx)
}

fn has_leading_temp_condition(prefix: &[&str]) -> bool {
    for (i, &tok) in prefix.iter().enumerate() {
        let lower = tok.to_ascii_lowercase();
        let clean = lower.trim_matches(['(', ')', ',', ';', ':', '[', ']']);
        if matches!(clean, "ta" | "tj" | "tc" | "tamb")
            || clean.starts_with("ta=")
            || clean.starts_with("tj=")
            || clean.starts_with("tc=")
            || clean.contains("°c")
            || clean.contains('℃')
        {
            return true;
        }
        if parse_bare_decimal(clean).is_some()
            && prefix.get(i + 1).is_some_and(|next| {
                next.contains("°C") || next.contains("°c") || next.contains('℃')
            })
        {
            return true;
        }
    }
    false
}

fn is_condition_unit_token(tok: &str) -> bool {
    let clean = tok.trim_matches([',', ';', ':', ')', ']', '(']);
    matches!(
        clean,
        "V" | "mV" | "°C" | "℃" | "kHz" | "MHz" | "Hz" | "mA" | "A" | "µA" | "μA"
    )
}

fn is_condition_numeric_unit_token(tok: &str) -> bool {
    let after_op = tok
        .rsplit(['=', '<', '>', '≤', '≥'])
        .next()
        .unwrap_or(tok)
        .trim_matches(['(', ')', '[', ']', ',', ';', ':']);
    if after_op.is_empty() || !after_op.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let compact: String = after_op
        .chars()
        .filter(|&c| !matches!(c, '[' | ']' | '(' | ')'))
        .collect();
    if let Some((num, unit)) = split_number_unit(&compact)
        && !unit.is_empty()
        && parse_bare_decimal(num).is_some()
        && is_condition_unit_token(unit)
    {
        return true;
    }
    false
}

fn is_header_prose_line(line: &str, words: &[&str]) -> bool {
    if words.len() > 24 {
        return true;
    }
    if line.ends_with('.') {
        let last = trim_column_header_word(words.last().copied().unwrap_or(""));
        if !matches!(
            last.as_str(),
            "min"
                | "minimum"
                | "typ"
                | "typical"
                | "nom"
                | "nominal"
                | "max"
                | "maximum"
                | "unit"
                | "units"
                | "cond"
                | "sym"
                | "param"
        ) {
            return true;
        }
    }
    words.iter().any(|w| {
        matches!(
            w.trim_matches(['(', ')', ',', ';', ':', '.'])
                .to_ascii_lowercase()
                .as_str(),
            "the"
                | "is"
                | "are"
                | "was"
                | "be"
                | "that"
                | "this"
                | "from"
                | "with"
                | "unless"
                | "apply"
                | "noted"
        )
    })
}

fn has_condition_column_cues(line: &str, words: &[&str]) -> bool {
    if is_header_prose_line(line, words) {
        return false;
    }
    let mut value_markers = 0usize;
    let mut op_markers = 0usize;
    let mut rail_markers = 0usize;
    let mut mode_markers = 0usize;
    for (i, &w) in words.iter().enumerate() {
        let lower = w.to_ascii_lowercase();
        let clean = lower.trim_matches(['(', ')', '[', ']', ',', ';', ':']);
        if clean.is_empty() {
            continue;
        }
        if is_condition_numeric_unit_token(w)
            || (parse_bare_decimal(clean).is_some()
                && words
                    .get(i + 1)
                    .is_some_and(|next| is_condition_unit_token(next)))
            || clean.contains("°c")
            || clean.contains('℃')
        {
            value_markers += 1;
        }
        if matches!(clean, "=" | "<=" | ">=" | "≤" | "≥" | "<" | ">")
            || clean.contains(['=', '≤', '≥'])
            || clean.contains("<=")
            || clean.contains(">=")
        {
            op_markers += 1;
        }
        let lhs = clean
            .split(['=', '<', '>', '≤', '≥'])
            .next()
            .unwrap_or(clean);
        if matches!(
            lhs,
            "vcc" | "vdd" | "vin" | "vio" | "vs" | "ta" | "tj" | "tc" | "tamb"
        ) {
            rail_markers += 1;
        }
        if clean == "mode" || clean.ends_with("-mode") {
            mode_markers += 1;
        }
    }
    value_markers >= 2 || op_markers >= 2 || rail_markers >= 2 || mode_markers >= 2
}

fn trim_column_header_word(w: &str) -> String {
    let mut s = w.trim_matches([',', ':', ';']);
    loop {
        let before = s;
        s = strip_trailing_footnote(s);
        s = s.trim_end_matches(['.', ',', ':', ';']);
        if s == before {
            break;
        }
    }
    s.trim_matches(['(', ')']).to_ascii_lowercase()
}

/// Match a parsed list of table super-header variant groups against `mpn`,
/// producing either a unique `MultiVariant` target or `AmbiguousMultiVariant`.
fn resolve_header_variant_groups(
    variant_groups: &[Vec<&str>],
    groups: usize,
    shared_prefix_groups: usize,
    mpn: &str,
    has_typ_header: bool,
    header_line: usize,
) -> ColumnLayout {
    let mut matched = None;
    for (col, group) in variant_groups.iter().enumerate() {
        if group.iter().any(|v| matches_mpn(v, mpn)) {
            if matched.is_some() {
                return ColumnLayout {
                    variants: VariantColumns::AmbiguousMultiVariant { total: groups },
                    has_min_max_header: true,
                    has_typ_header,
                    header_line: Some(header_line),
                };
            }
            matched = Some(col);
        }
    }
    let variants = match matched {
        Some(col) => VariantColumns::MultiVariant {
            total: groups,
            target: shared_prefix_groups + col,
            shared_prefix_groups,
        },
        None => VariantColumns::AmbiguousMultiVariant { total: groups },
    };
    ColumnLayout {
        variants,
        has_min_max_header: true,
        has_typ_header,
        header_line: Some(header_line),
    }
}

/// Detect whether the nearest table column header above `row_start_line` on
/// `page` defines a single `MIN [NOM/TYP] MAX` column group or `K >= 2`
/// ordered variant column groups (e.g. `SN54HC595  SN74HC595` above
/// `MIN NOM MAX  MIN NOM MAX`), whether a `TYP`/`NOM` column is present, and,
/// if multi-variant, which column belongs to `mpn`.
fn detect_column_layout(lines: &[&str], row_start_line: usize, mpn: &str) -> ColumnLayout {
    const MAX_HEADER_LOOKBACK: usize = 80;
    let floor = row_start_line.saturating_sub(MAX_HEADER_LOOKBACK);
    for idx in (floor..row_start_line).rev() {
        let line = lines[idx].trim();
        if line.is_empty() {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.len() > 16 {
            continue;
        }
        if line.ends_with('.') {
            let last_clean = trim_column_header_word(words.last().copied().unwrap_or(""));
            if !matches!(
                last_clean.as_str(),
                "min"
                    | "minimum"
                    | "typ"
                    | "typical"
                    | "nom"
                    | "nominal"
                    | "max"
                    | "maximum"
                    | "unit"
                    | "units"
                    | "cond"
                    | "sym"
                    | "param"
            ) {
                continue;
            }
        }
        if words.iter().any(|w| {
            matches!(
                w.to_ascii_lowercase().as_str(),
                "the" | "is" | "are" | "was" | "be" | "that" | "this" | "from" | "with"
            )
        }) {
            continue;
        }
        let mut min_count = 0usize;
        let mut typ_count = 0usize;
        let mut max_count = 0usize;
        for (w_idx, w) in words.iter().enumerate() {
            if w_idx > 0 && is_condition_operator(words[w_idx - 1]) {
                continue;
            }
            let lower = trim_column_header_word(w);
            if matches!(lower.as_str(), "min" | "minimum") {
                min_count += 1;
            } else if matches!(lower.as_str(), "typ" | "typical" | "nom" | "nominal") {
                typ_count += 1;
            } else if matches!(lower.as_str(), "max" | "maximum") {
                max_count += 1;
            }
        }
        if min_count == 0 || max_count == 0 {
            continue;
        }
        let has_typ_header = typ_count > 0;
        let groups = min_count.max(max_count);
        if groups <= 1 {
            return ColumnLayout {
                variants: VariantColumns::Single,
                has_min_max_header: true,
                has_typ_header,
                header_line: Some(idx),
            };
        }
        // Look at this line and up to 3 preceding non-empty lines for `groups`
        // ordered variant-code headers, leading `TA = 25°C` + variant headers,
        // or condition-column super-headers (e.g. `VDD = [1.8, 5.5]V ...`,
        // `Standard-mode Fast-mode Fast-mode Plus`). Also collect split
        // super-header lines (e.g. `SN54HC164\nPARAMETER VCC SN74HC164 UNIT` or
        // `TA = 25°C SN54HCT125\nSN74HCT125`) in case variant headers wrap across
        // consecutive header lines.
        let mut seen_non_empty = 0usize;
        let mut saw_condition_header = false;
        let mut saw_competing_variant_below = false;
        let mut split_header_lines: Vec<Vec<&str>> = Vec::new();
        let mut split_stopped = false;
        for h_idx in (floor..=idx).rev() {
            let h_line = lines[h_idx].trim();
            if h_line.is_empty() {
                continue;
            }
            if h_idx < idx {
                seen_non_empty += 1;
                if seen_non_empty > 3 {
                    break;
                }
            }
            let h_tokens: Vec<&str> = h_line.split_whitespace().collect();
            let (variant_groups, first_var_idx) = parse_header_variant_groups(&h_tokens);
            if variant_groups.len() == groups {
                return resolve_header_variant_groups(
                    &variant_groups,
                    groups,
                    0,
                    mpn,
                    has_typ_header,
                    idx,
                );
            }
            if variant_groups.len() + 1 == groups
                && !variant_groups.is_empty()
                && let Some(first_idx) = first_var_idx
                && has_leading_temp_condition(&h_tokens[..first_idx])
            {
                return resolve_header_variant_groups(
                    &variant_groups,
                    groups,
                    1,
                    mpn,
                    has_typ_header,
                    idx,
                );
            }
            if h_idx < idx && !split_stopped {
                let starts_table_title = h_tokens.first().is_some_and(|t| {
                    t.eq_ignore_ascii_case("table") || t.eq_ignore_ascii_case("figure")
                });
                if is_header_prose_line(h_line, &h_tokens)
                    || h_tokens.len() > 12
                    || starts_table_title
                {
                    split_stopped = true;
                } else {
                    split_header_lines.push(h_tokens.clone());
                }
            }
            let has_competing_variant_on_line = variant_groups
                .iter()
                .flatten()
                .any(|v| !matches_mpn(v, mpn));
            if !saw_competing_variant_below
                && !has_competing_variant_on_line
                && has_condition_column_cues(h_line, &h_tokens)
            {
                saw_condition_header = true;
            }
            if has_competing_variant_on_line {
                saw_competing_variant_below = true;
            }
        }
        if split_header_lines.len() >= 2 {
            let mut combined: Vec<&str> = Vec::new();
            for line_toks in split_header_lines.into_iter().rev() {
                combined.extend(line_toks);
            }
            let (variant_groups, first_var_idx) = parse_header_variant_groups(&combined);
            if variant_groups.len() == groups {
                return resolve_header_variant_groups(
                    &variant_groups,
                    groups,
                    0,
                    mpn,
                    has_typ_header,
                    idx,
                );
            }
            if variant_groups.len() + 1 == groups
                && !variant_groups.is_empty()
                && let Some(first_idx) = first_var_idx
                && has_leading_temp_condition(&combined[..first_idx])
            {
                return resolve_header_variant_groups(
                    &variant_groups,
                    groups,
                    1,
                    mpn,
                    has_typ_header,
                    idx,
                );
            }
        }
        let variants = if saw_condition_header {
            VariantColumns::ConditionGroups { total: groups }
        } else {
            VariantColumns::AmbiguousMultiVariant { total: groups }
        };
        return ColumnLayout {
            variants,
            has_min_max_header: true,
            has_typ_header,
            header_line: Some(idx),
        };
    }
    ColumnLayout {
        variants: VariantColumns::Single,
        has_min_max_header: false,
        has_typ_header: false,
        header_line: None,
    }
}

fn is_condition_operator(tok: &str) -> bool {
    matches!(tok, "=" | "<" | ">" | "≤" | "≥" | "@" | "±")
        || tok.ends_with(['=', '<', '>', '≤', '≥'])
}

fn is_paren_footnote_token(tok: &str) -> bool {
    tok.strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
        .is_some_and(|inner| {
            !inner.is_empty()
                && inner.len() <= 3
                && inner.bytes().all(|b| b.is_ascii_digit() || b == b',')
        })
}

fn unit_matches(tok_unit: &str, expected: &str) -> bool {
    let clean = tok_unit.trim_end_matches([',', ';', '.']);
    clean == expected
        || (matches!(expected, "V" | "A")
            && clean
                .strip_prefix(expected)
                .is_some_and(|s| matches!(s, "dc" | "DC" | "ac" | "AC")))
}

/// True when the token at `unit_idx` is a unit belonging to a condition
/// expression (e.g. `Vin = 5 V`, `IO = 100 mA`, `TA = 25 °C`, `at 25 °C`,
/// `4.3 V ≤ VIN ≤ 5.5 V`) rather than a row-level merged unit column token.
fn token_is_condition_unit(tokens: &[&str], unit_idx: usize) -> bool {
    if tokens
        .get(unit_idx + 1)
        .is_some_and(|t| matches!(*t, "≤" | "≥" | "<" | ">"))
    {
        return true;
    }
    let Some(prev_idx) = unit_idx.checked_sub(1) else {
        return false;
    };
    let prev = tokens[prev_idx];
    if parse_bare_decimal(prev).is_none() {
        return false;
    }
    let mut scan = prev_idx;
    while scan > 0 {
        let p = tokens[scan - 1];
        if is_condition_operator(p) || p.eq_ignore_ascii_case("at") {
            return true;
        }
        if matches!(
            p,
            "to" | "TO" | "~" | "-" | "\u{2013}" | "\u{2014}" | "\u{2212}"
        ) && scan >= 2
            && parse_bare_decimal(tokens[scan - 2]).is_some()
        {
            scan -= 2;
            continue;
        }
        break;
    }
    false
}

/// True when `tokens[..before_idx]` contains a row-level merged unit token
/// matching `unit` (e.g. `Dropout Voltage IO = 100 mA 1.00 1.15 V IO = 800 mA 1.10 1.2`),
/// excluding units attached to condition assignments (`Vin = 5 V`, `IO = 100 mA`).
fn has_earlier_merged_unit_token(tokens: &[&str], before_idx: usize, unit: &str) -> bool {
    for k in (0..before_idx).rev() {
        let tok = tokens[k];
        let clean = tok.trim_matches(['(', ')', ',', ';', '.']);
        if unit_matches(clean, unit) && !token_is_condition_unit(tokens, k) {
            // Require either a parenthesized column unit like `(V)` or a standalone
            // unit token following a numeric column value (so arbitrary prose letters
            // like `V` inside a label don't spoof a unit).
            let is_paren_unit = tok.starts_with('(') && tok.ends_with(')');
            let follows_num = k > 0
                && (parse_bare_decimal(tokens[k - 1]).is_some()
                    || tokens[k - 1].ends_with('%')
                    || is_paren_footnote_token(tokens[k - 1]));
            if is_paren_unit || follows_num {
                return true;
            }
        }
    }
    false
}

/// True when the bare numeric token at `idx` belongs to a column whose
/// trailing unit matches `unit` (skipping sibling numeric columns, slash/range
/// separators, and `%` multipliers such as `VOUT *101.5%`), so unrelated
/// column values (e.g. `3.0 3.6 V` on a `FR = 133MHz` row) are never mixed
/// into `MHz` column checks. When no trailing unit follows `idx` (merged unit
/// cell printed on an earlier subrow), falls back to an earlier row-level
/// merged unit token in `tokens[..idx]`.
fn bare_number_matches_unit(tokens: &[&str], idx: usize, unit: &str) -> bool {
    for j in (idx + 1)..tokens.len() {
        let tok = tokens[j];
        if parse_bare_decimal(tok).is_some()
            || tok.ends_with('%')
            || is_paren_footnote_token(tok)
            || tok.eq_ignore_ascii_case("to")
            || matches!(
                tok,
                "/" | "~"
                    | "\u{ff5e}"
                    | ".."
                    | "..."
                    | "\u{2026}"
                    | "-"
                    | "--"
                    | "\u{2012}"
                    | "\u{2013}"
                    | "\u{2014}"
                    | "\u{2212}"
                    | "\u{00b1}"
                    | "N/A"
                    | "n/a"
            )
            || tokens.get(j + 1).is_some_and(|next| next.ends_with('%'))
        {
            continue;
        }
        // Start of a subsequent subrow's condition (e.g. `IO = 800 mA` after
        // `1.10 1.2`) means this subrow had no trailing unit of its own -> fall back.
        if tok.contains('=')
            || tokens
                .get(j + 1)
                .is_some_and(|next| is_condition_operator(next) || next.starts_with('='))
        {
            return has_earlier_merged_unit_token(tokens, idx, unit);
        }
        if let Some((num, tok_unit)) = split_number_unit(tok)
            && !tok_unit.is_empty()
            && parse_bare_decimal(num).is_some()
        {
            return unit_matches(tok_unit, unit);
        }
        return unit_matches(tok, unit);
    }
    has_earlier_merged_unit_token(tokens, idx, unit)
}

fn is_note_ref_keyword(token: &str) -> bool {
    let clean = token
        .trim_matches(['(', ')', '[', ']', '.', ':', ',', ';'])
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "note"
            | "notes"
            | "footnote"
            | "footnotes"
            | "ref"
            | "refs"
            | "table"
            | "tables"
            | "figure"
            | "figures"
            | "fig"
            | "figs"
            | "section"
            | "sections"
            | "sec"
    )
}

fn is_comma_ref_num(token: &str) -> bool {
    let Some(stem) = token.strip_suffix(',') else {
        return false;
    };
    let stem = stem.trim_start_matches(['(', '[']);
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())
}

fn tokenize_with_lines<'a>(
    quote_slice: &'a str,
    quote_start: usize,
    line_starts: &[(usize, usize)],
) -> (Vec<&'a str>, Vec<usize>) {
    let mut tokens = Vec::new();
    let mut tok_lines = Vec::new();
    let mut line_cursor = 0usize;
    let bytes = quote_slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len()
            && quote_slice[i..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            i += quote_slice[i..].chars().next().map_or(1, char::len_utf8);
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len()
            && !quote_slice[i..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            i += quote_slice[i..].chars().next().map_or(1, char::len_utf8);
        }
        let abs_pos = quote_start + start;
        while line_cursor + 1 < line_starts.len() && line_starts[line_cursor + 1].0 <= abs_pos {
            line_cursor += 1;
        }
        let orig_line = line_starts.get(line_cursor).map_or(0, |&(_, l)| l);
        tokens.push(&quote_slice[start..i]);
        tok_lines.push(orig_line);
    }
    (tokens, tok_lines)
}

fn prev_is_note_ref(tokens: &[&str], tok_lines: &[usize], idx: usize) -> bool {
    let cur_line = tok_lines[idx];
    let mut cursor = idx;
    let mut steps = 0usize;
    while cursor > 0 && steps < 6 {
        if tok_lines[cursor - 1] != cur_line {
            break;
        }
        let Some(&prev) = tokens.get(cursor - 1) else {
            break;
        };
        if is_note_ref_keyword(prev) {
            return true;
        }
        if is_comma_ref_num(prev) {
            cursor -= 1;
            steps += 1;
            continue;
        }
        if (prev.eq_ignore_ascii_case("and") || prev == "&")
            && let Some(&before) = cursor.checked_sub(2).and_then(|j| tokens.get(j))
            && tok_lines[cursor - 2] == cur_line
        {
            let stem = before.trim_matches(['(', '[', ',']);
            if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
                cursor -= 2;
                steps += 1;
                continue;
            }
        }
        break;
    }
    false
}

fn leading_alpha_prefix(s: &str) -> &str {
    let end = s
        .bytes()
        .position(|b| !b.is_ascii_alphabetic())
        .unwrap_or(s.len());
    &s[..end]
}

struct InlineVariantGroup {
    start_tok: usize,
    end_tok: usize,
    matches_mpn: bool,
}

struct InlineVariantLayout {
    groups: Vec<InlineVariantGroup>,
    target_group: usize,
    tok_indices: Vec<usize>,
}

fn is_shorthand_variant_suffix(clean: &str) -> bool {
    let Some(rest) = clean.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 5
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'/')
}

/// Detect inline device-variant groups printed inside `quote_slice` (e.g.
/// `B220/A, B230/A, B240/A B250/A, B260/A` or `B520C, B530C, B540C B550C, B560C`).
/// Returns `Some` only when at least one token matches `mpn` and exactly one
/// grouped device-variant cluster matches `mpn`.
fn detect_inline_variant_layout(tokens: &[&str], mpn: &str) -> Option<InlineVariantLayout> {
    let is_cond_adjacent = |idx: usize| -> bool {
        idx.checked_sub(1)
            .and_then(|p| tokens.get(p))
            .is_some_and(|t| is_condition_operator(t))
            || tokens
                .get(idx + 1)
                .is_some_and(|t| is_condition_operator(t) || t.starts_with('='))
    };

    let mut matched_prefixes: Vec<&str> = Vec::new();
    for (i, &raw) in tokens.iter().enumerate() {
        if is_cond_adjacent(i) {
            continue;
        }
        let clean = raw.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
        if is_variant_header_token(clean) && matches_mpn(clean, mpn) {
            let pfx = leading_alpha_prefix(clean);
            if !pfx.is_empty() && !matched_prefixes.iter().any(|p| p.eq_ignore_ascii_case(pfx)) {
                matched_prefixes.push(pfx);
            }
        }
    }
    if matched_prefixes.is_empty() {
        return None;
    }

    let mut groups: Vec<InlineVariantGroup> = Vec::new();
    let mut tok_indices: Vec<usize> = Vec::new();
    let mut chain_next = false;
    for (i, &raw) in tokens.iter().enumerate() {
        if raw == "," {
            if !groups.is_empty() {
                chain_next = true;
            }
            continue;
        }
        if !groups.is_empty()
            && (raw.eq_ignore_ascii_case("and") || raw == "&" || raw.eq_ignore_ascii_case("or"))
            && (chain_next || groups.last().is_some_and(|g| i == g.end_tok + 1))
        {
            chain_next = true;
            continue;
        }
        if is_cond_adjacent(i) {
            chain_next = false;
            continue;
        }
        let trailing_comma = raw.ends_with(',');
        let clean = raw.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
        if chain_next
            && is_shorthand_variant_suffix(clean)
            && let Some(last) = groups.last_mut()
        {
            last.end_tok = i;
            tok_indices.push(i);
            chain_next = trailing_comma;
            continue;
        }
        let is_family_variant = is_variant_header_token(clean)
            && (matches_mpn(clean, mpn)
                || matched_prefixes
                    .iter()
                    .any(|p| leading_alpha_prefix(clean).eq_ignore_ascii_case(p)));
        if is_family_variant {
            let is_match = matches_mpn(clean, mpn);
            tok_indices.push(i);
            if chain_next && let Some(last) = groups.last_mut() {
                last.end_tok = i;
                last.matches_mpn |= is_match;
            } else {
                groups.push(InlineVariantGroup {
                    start_tok: i,
                    end_tok: i,
                    matches_mpn: is_match,
                });
            }
            chain_next = trailing_comma;
        } else {
            chain_next = false;
        }
    }

    let mut matched_group = None;
    for (idx, g) in groups.iter().enumerate() {
        if g.matches_mpn {
            if matched_group.is_some() {
                return None;
            }
            matched_group = Some(idx);
        }
    }
    let target_group = matched_group?;
    Some(InlineVariantLayout {
        groups,
        target_group,
        tok_indices,
    })
}

/// True when `tokens[idx]` is a bare pin index inside a phrase like
/// `Pin 1 to pin 2 5.0 V`, `Pin 1 to 2 or Pin 2 to 1 5.5 V`, or
/// `Pin 5 to 2 5 V` (not a rating value like `per I/O pin 25 mA`).
fn is_pin_index_token(tokens: &[&str], tok_lines: &[usize], idx: usize, unit: &str) -> bool {
    let is_per_pin_qualifier = |pos: usize| -> bool {
        let w = tokens[pos]
            .trim_matches(['(', ')', '[', ']', ',', ';', ':', '.'])
            .to_ascii_lowercase();
        matches!(
            w.as_str(),
            "per" | "each" | "single" | "any" | "i/o" | "output" | "input" | "gpio"
        )
    };
    let tok = tokens[idx];
    if tok.is_empty() || tok.len() > 3 || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if tokens
        .get(idx + 1)
        .is_some_and(|next| unit_matches(next, unit))
    {
        return false;
    }
    if idx == 0 || tok_lines[idx - 1] != tok_lines[idx] {
        return false;
    }
    let prev = tokens[idx - 1]
        .trim_matches(['(', ')', '[', ']', ',', ';', ':', '.'])
        .to_ascii_lowercase();
    if prev == "pin" || prev == "pins" {
        if idx >= 2 && tok_lines[idx - 2] == tok_lines[idx] && is_per_pin_qualifier(idx - 2) {
            return false;
        }
        return true;
    }
    // Second pin index in `Pin <N> to <M>` / `Pin <N> - <M>` / `Pin <N> / <M>` / `Pin <N> and <M>`.
    if idx >= 3
        && tok_lines[idx - 2] == tok_lines[idx]
        && tok_lines[idx - 3] == tok_lines[idx]
        && matches!(
            prev.as_str(),
            "to" | "-" | "\u{2013}" | "\u{2014}" | "\u{2212}" | "/" | "and" | "&"
        )
    {
        let first_pin = tokens[idx - 2];
        let kw = tokens[idx - 3]
            .trim_matches(['(', ')', '[', ']', ',', ';', ':', '.'])
            .to_ascii_lowercase();
        if (kw == "pin" || kw == "pins")
            && !first_pin.is_empty()
            && first_pin.len() <= 3
            && first_pin.bytes().all(|b| b.is_ascii_digit())
            && !(idx >= 4 && tok_lines[idx - 4] == tok_lines[idx] && is_per_pin_qualifier(idx - 4))
        {
            return true;
        }
    }
    false
}

struct ColumnCheckCtx<'a> {
    quote_slice: &'a str,
    quote_start: usize,
    line_starts: &'a [(usize, usize)],
    layout: ColumnLayout,
    conditions: &'a [String],
    inline_variants: Option<&'a InlineVariantLayout>,
}

/// Extract `(token_index, orig_line, value)` numeric column entries from
/// `quote_slice`, skipping condition assignments (`TA = 25 °C`, `VIN = 4.3 V`),
/// parenthesized footnote markers (`(1)`), same-line note/table/figure
/// references (`Note 1`, `Note 1, 2`), and bare numbers belonging to columns
/// with a different unit.
fn extract_range_row_numbers_detailed(
    quote_slice: &str,
    quote_start: usize,
    line_starts: &[(usize, usize)],
    unit: &str,
) -> Vec<(usize, usize, Decimal)> {
    let (tokens, tok_lines) = tokenize_with_lines(quote_slice, quote_start, line_starts);
    let mut out = Vec::new();
    for (i, &raw_tok) in tokens.iter().enumerate() {
        let prev_is_cond = i
            .checked_sub(1)
            .and_then(|p| tokens.get(p))
            .is_some_and(|t| is_condition_operator(t));
        let next_is_cmp = tokens
            .get(i + 1)
            .is_some_and(|t| matches!(*t, "≤" | "≥" | "<" | ">"));
        let prev_is_note_ref = prev_is_note_ref(&tokens, &tok_lines, i);
        let is_pin_idx = is_pin_index_token(&tokens, &tok_lines, i, unit);
        if prev_is_cond || next_is_cmp || prev_is_note_ref || is_pin_idx {
            continue;
        }
        let orig_line = tok_lines[i];
        let tok = if raw_tok.starts_with("..") {
            raw_tok.trim_start_matches('.')
        } else {
            raw_tok
        };
        if let Some(v) = parse_bare_decimal(tok) {
            let followed_by_cond_unit = tokens
                .get(i + 2)
                .is_some_and(|t| matches!(*t, "≤" | "≥" | "<" | ">"));
            if !followed_by_cond_unit && bare_number_matches_unit(&tokens, i, unit) {
                out.push((i, orig_line, v));
            }
            continue;
        }
        if let Some((a, b)) = split_range_text(tok)
            && let (Some((a_num, a_unit)), Some((b_num, b_unit))) =
                (split_number_unit(a), split_number_unit(b))
            && (a_unit.is_empty() || unit_matches(a_unit, unit))
            && (b_unit.is_empty() || unit_matches(b_unit, unit))
            && let (Some(av), Some(bv)) = (parse_bare_decimal(a_num), parse_bare_decimal(b_num))
        {
            out.push((i, orig_line, av));
            out.push((i, orig_line, bv));
            continue;
        }
        if let Some((num, tok_unit)) = split_number_unit(tok)
            && !tok_unit.is_empty()
            && unit_matches(tok_unit, unit)
            && let Some(v) = parse_bare_decimal(num)
        {
            out.push((i, orig_line, v));
        }
    }
    out
}

/// Extract numeric column values from `quote_slice` for range-bound and
/// multi-variant column validation.
fn extract_range_row_numbers(
    quote_slice: &str,
    quote_start: usize,
    line_starts: &[(usize, usize)],
    unit: &str,
) -> Vec<Decimal> {
    extract_range_row_numbers_detailed(quote_slice, quote_start, line_starts, unit)
        .into_iter()
        .map(|(_, _, v)| v)
        .collect()
}

/// Extract numeric entries for `ctx`, isolating only the matching MPN group's
/// values when `ctx.inline_variants` contains `>= 2` inline device groups
/// (either interleaved `GroupA 0.50 V GroupB 0.70 V` or stacked column-parallel
/// `GroupA\nGroupB VF — — 0.50\n0.70 V`).
fn extract_numbers_for_ctx(
    unit: &str,
    ctx: &ColumnCheckCtx<'_>,
) -> Option<Vec<(usize, usize, Decimal)>> {
    let entries =
        extract_range_row_numbers_detailed(ctx.quote_slice, ctx.quote_start, ctx.line_starts, unit);
    let Some(iv) = ctx.inline_variants else {
        return Some(entries);
    };
    if iv.groups.len() < 2 {
        return Some(entries);
    }
    let first_end = iv.groups[0].end_tok;
    let last_start = iv.groups[iv.groups.len() - 1].start_tok;
    let last_end = iv.groups[iv.groups.len() - 1].end_tok;
    let interleaved = entries
        .iter()
        .any(|&(tok_idx, _, _)| tok_idx > first_end && tok_idx < last_start);
    if interleaved {
        let seg_start = iv.groups[iv.target_group].end_tok;
        let seg_end = iv
            .groups
            .get(iv.target_group + 1)
            .map_or(usize::MAX, |g| g.start_tok);
        let filtered: Vec<(usize, usize, Decimal)> = entries
            .into_iter()
            .filter(|&(tok_idx, _, _)| tok_idx > seg_start && tok_idx < seg_end)
            .collect();
        return (!filtered.is_empty()).then_some(filtered);
    }
    // Stacked column-parallel layout: all `G` groups appear before the numbers,
    // and each column lists its `G` group values consecutively (`[c0_g0, c0_g1, ...]`).
    // Exception: when `G` variants are stacked vertically one-per-line in a shared
    // part-number cell (e.g. `LM339DT\nLM339ADT\n0 °C, +70 °C`) while all values
    // lie on a single line, those values belong to the shared merged cell rather
    // than separate stacked sub-rows.
    let g_count = iv.groups.len();
    let after: Vec<(usize, usize, Decimal)> = entries
        .into_iter()
        .filter(|&(tok_idx, _, _)| tok_idx > last_end)
        .collect();
    if !after.is_empty() {
        let (_, tok_lines) = tokenize_with_lines(ctx.quote_slice, ctx.quote_start, ctx.line_starts);
        let all_groups_distinct_lines = iv.groups.windows(2).all(|w| {
            let l0 = tok_lines.get(w[0].end_tok).copied().unwrap_or(0);
            let l1 = tok_lines.get(w[1].start_tok).copied().unwrap_or(0);
            l0 < l1
        });
        let all_values_same_line = after.iter().all(|e| e.1 == after[0].1);
        if all_groups_distinct_lines && all_values_same_line {
            return Some(after);
        }
    }
    if after.len() < g_count || !after.len().is_multiple_of(g_count) {
        return None;
    }
    let cols = after.len() / g_count;
    let selected: Vec<(usize, usize, Decimal)> = (0..cols)
        .map(|c| after[c * g_count + iv.target_group])
        .collect();
    Some(selected)
}

/// Verify that a ranged spec `[lo, hi]` uses the actual outer `[min, max]`
/// endpoints of its target column group — never an interior `Nom`/`Typ`
/// column (`2–5 V` on `2 5 6 V`, `1.8–3.3 V` on `1.62 1.8 / 3.3 3.63 V`) and
/// never another variant's column (`-55 to +125 °C` on SN54 when targeting SN74).
fn range_bounds_ok(norm_value: &str, ctx: &ColumnCheckCtx<'_>) -> bool {
    let Some((lo, hi, unit)) = parse_range_endpoints(norm_value) else {
        return true;
    };
    let Some(entries) = extract_numbers_for_ctx(unit, ctx) else {
        return false;
    };
    let nums: Vec<Decimal> = entries.into_iter().map(|(_, _, v)| v).collect();
    if nums.len() < 2 {
        return false;
    }
    match ctx.layout.variants {
        VariantColumns::AmbiguousMultiVariant { total } => {
            if total < 2 || nums.len() < 2 * total || !nums.len().is_multiple_of(total) {
                return false;
            }
            let chunk = nums.len() / total;
            let first_slice = &nums[0..chunk];
            (1..total).all(|g| &nums[g * chunk..(g + 1) * chunk] == first_slice)
                && first_slice.len() >= 2
                && first_slice.windows(2).all(|w| w[0] <= w[1])
                && lo == first_slice[0]
                && hi == first_slice[first_slice.len() - 1]
        }
        VariantColumns::ConditionGroups { total } => {
            if total >= 2 && nums.len() >= 2 * total && nums.len().is_multiple_of(total) {
                let chunk = nums.len() / total;
                return (0..total).any(|g| {
                    let slice = &nums[g * chunk..(g + 1) * chunk];
                    slice.len() >= 2
                        && slice.windows(2).all(|w| w[0] <= w[1])
                        && lo == slice[0]
                        && hi == slice[slice.len() - 1]
                });
            }
            false
        }
        VariantColumns::MultiVariant { total, target, .. } => {
            if total == 0
                || target >= total
                || nums.len() < 2 * total
                || !nums.len().is_multiple_of(total)
            {
                return false;
            }
            let chunk = nums.len() / total;
            let slice = &nums[target * chunk..(target + 1) * chunk];
            slice.len() >= 2
                && slice.windows(2).all(|w| w[0] <= w[1])
                && lo == slice[0]
                && hi == slice[slice.len() - 1]
        }
        VariantColumns::Single => {
            let mut start = 0usize;
            for i in 1..=nums.len() {
                if i == nums.len() || nums[i] < nums[i - 1] {
                    let group = &nums[start..i];
                    if group.len() >= 2 && lo == group[0] && hi == group[group.len() - 1] {
                        return true;
                    }
                    start = i;
                }
            }
            false
        }
    }
}

/// Partition a 3-column `Min / Typ / Max` slice into strictly separated
/// `(mins, typs, maxs)` column groups, supporting both single-row (`[min, typ, max]`),
/// column-major stacked multi-subrow (`[min0, min1, typ0, typ1, max0, max1]`),
/// and row-major repeated multi-subrow (`[min0, typ0, max0, min1, typ1, max1]`) layouts.
fn partition_min_typ_max(slice: &[Decimal]) -> Option<(Vec<Decimal>, Vec<Decimal>, Vec<Decimal>)> {
    if slice.len() < 3 || !slice.len().is_multiple_of(3) {
        return None;
    }
    let k = slice.len() / 3;
    let mins = &slice[0..k];
    let typs = &slice[k..2 * k];
    let maxs = &slice[2 * k..3 * k];
    if let (Some(max_min), Some(min_typ), Some(max_typ), Some(min_max)) = (
        mins.iter().copied().max(),
        typs.iter().copied().min(),
        typs.iter().copied().max(),
        maxs.iter().copied().min(),
    ) && max_min < min_typ
        && max_typ < min_max
    {
        return Some((mins.to_vec(), typs.to_vec(), maxs.to_vec()));
    }
    if k >= 2
        && (0..k).all(|r| slice[3 * r] < slice[3 * r + 1] && slice[3 * r + 1] < slice[3 * r + 2])
    {
        let r_mins = (0..k).map(|r| slice[3 * r]).collect();
        let r_typs = (0..k).map(|r| slice[3 * r + 1]).collect();
        let r_maxs = (0..k).map(|r| slice[3 * r + 2]).collect();
        return Some((r_mins, r_typs, r_maxs));
    }
    None
}

/// Partition a 2-column `Min / Max` slice into strictly separated `(mins, maxs)`
/// column groups (supporting both column-major and row-major subrows).
fn partition_min_max(slice: &[Decimal]) -> Option<(Vec<Decimal>, Vec<Decimal>)> {
    if slice.len() < 2 || !slice.len().is_multiple_of(2) {
        return None;
    }
    let k = slice.len() / 2;
    let mins = &slice[0..k];
    let maxs = &slice[k..2 * k];
    if let (Some(max_min), Some(min_max)) = (mins.iter().copied().max(), maxs.iter().copied().min())
        && max_min < min_max
    {
        return Some((mins.to_vec(), maxs.to_vec()));
    }
    if k >= 2 && (0..k).all(|r| slice[2 * r] < slice[2 * r + 1]) {
        let r_mins = (0..k).map(|r| slice[2 * r]).collect();
        let r_maxs = (0..k).map(|r| slice[2 * r + 1]).collect();
        return Some((r_mins, r_maxs));
    }
    None
}

/// True when `quote_slice` prints a placeholder dash (`-`, `—`, `–`, `--`, `N/A`)
/// strictly between `lo` and `hi` (e.g. `3.251 — 3.349 V` for a blank `Typ` column).
fn has_blank_middle_column(quote_slice: &str, lo: Decimal, hi: Decimal) -> bool {
    let tokens: Vec<&str> = quote_slice.split_whitespace().collect();
    let mut lo_pos = None;
    for (i, &tok) in tokens.iter().enumerate() {
        let Some(v) = parse_bare_decimal(tok) else {
            continue;
        };
        if lo_pos.is_none() && v == lo {
            lo_pos = Some(i);
        } else if let Some(start) = lo_pos
            && v == hi
        {
            return tokens[start + 1..i].iter().any(|t| {
                matches!(
                    *t,
                    "-" | "--" | "\u{2013}" | "\u{2014}" | "\u{2212}" | "N/A" | "n/a"
                )
            });
        }
    }
    false
}

fn conditions_mention_25c(conditions: &[String]) -> bool {
    conditions.iter().any(|c| {
        let cc = compact_condition(c);
        let bytes = cc.as_bytes();
        for (i, _) in cc.match_indices("25") {
            let prev_ok = i == 0
                || (!bytes[i - 1].is_ascii_digit() && bytes[i - 1] != b'-' && bytes[i - 1] != b'.');
            let rest = &cc[i + 2..];
            let next_ok = rest.starts_with("°c") || rest.starts_with('℃');
            if prev_ok && next_ok {
                return true;
            }
        }
        false
    })
}

fn single_slice_semantic_ok(
    slice: &[Decimal],
    val: Decimal,
    meaning: &str,
    resolved_kind: &str,
    quote_slice: &str,
    layout: ColumnLayout,
) -> bool {
    if slice.len() < 2 {
        return true;
    }
    if let Some((mins, typs, maxs)) = partition_min_typ_max(slice) {
        return match meaning {
            "exact_nominal" | "typical" => typs.contains(&val),
            "minimum_rating" => mins.contains(&val),
            "maximum_limit" => maxs.contains(&val),
            _ => false,
        };
    }
    if layout.has_min_max_header
        && let Some((lows, highs)) = partition_min_max(slice)
    {
        return match meaning {
            "maximum_limit" => highs.contains(&val),
            "minimum_rating" => {
                lows.contains(&val)
                    || (resolved_kind == "capability"
                        && lows.iter().zip(highs.iter()).any(|(&lo, &hi)| {
                            hi == val
                                && (lo <= Decimal(0)
                                    || !layout.has_typ_header
                                    || has_blank_middle_column(quote_slice, lo, hi))
                        }))
            }
            "exact_nominal" | "typical" => {
                layout.has_typ_header
                    && !lows
                        .iter()
                        .zip(highs.iter())
                        .any(|(&lo, &hi)| has_blank_middle_column(quote_slice, lo, hi))
            }
            _ => false,
        };
    }
    if matches!(meaning, "exact_nominal" | "typical")
        && slice.len() == 2
        && slice[0] < slice[1]
        && has_blank_middle_column(quote_slice, slice[0], slice[1])
    {
        return false;
    }
    true
}

/// Verify that a single-value (non-range) rating matches the semantic column
/// implied by its `meaning` and resolved `kind` (`exact_nominal`/`typical` ->
/// `Typ`/`Nom`, `minimum_rating` -> `Min` or upper capability bound on
/// `0..cap` / pure `Min/Max` / blank-`Typ` rows, `maximum_limit` -> `Max`) and,
/// on multi-variant tables, belongs to the target MPN's variant column.
fn single_value_column_ok(
    norm_value: &str,
    meaning: &str,
    resolved_kind: &str,
    ctx: &ColumnCheckCtx<'_>,
) -> bool {
    if parse_range_endpoints(norm_value).is_some() {
        return true;
    }
    let filtered_inline = ctx.inline_variants.is_some_and(|iv| iv.groups.len() >= 2);
    let Some((num_str, unit)) = split_number_unit(norm_value) else {
        return !filtered_inline;
    };
    let Some(val) = parse_bare_decimal(num_str) else {
        return !filtered_inline;
    };
    let Some(entries) = extract_numbers_for_ctx(unit, ctx) else {
        return false;
    };
    let nums: Vec<Decimal> = entries.iter().map(|&(_, _, v)| v).collect();
    if filtered_inline && !nums.contains(&val) {
        return false;
    }
    if !nums.is_empty() && !nums.contains(&val) {
        return false;
    }
    if nums.len() < 2 {
        return true;
    }
    match ctx.layout.variants {
        VariantColumns::AmbiguousMultiVariant { total } => {
            if total < 2 || nums.len() < total || !nums.len().is_multiple_of(total) {
                return false;
            }
            let chunk = nums.len() / total;
            let first_slice = &nums[0..chunk];
            if !(1..total).all(|g| &nums[g * chunk..(g + 1) * chunk] == first_slice)
                || !first_slice.contains(&val)
            {
                return false;
            }
            single_slice_semantic_ok(
                first_slice,
                val,
                meaning,
                resolved_kind,
                ctx.quote_slice,
                ctx.layout,
            )
        }
        VariantColumns::ConditionGroups { total } => {
            if total >= 2 && nums.len() >= total && nums.len().is_multiple_of(total) {
                let chunk = nums.len() / total;
                return (0..total).any(|g| {
                    let group_slice = &nums[g * chunk..(g + 1) * chunk];
                    group_slice.contains(&val)
                        && single_slice_semantic_ok(
                            group_slice,
                            val,
                            meaning,
                            resolved_kind,
                            ctx.quote_slice,
                            ctx.layout,
                        )
                });
            }
            if nums.len() <= 3 {
                return single_slice_semantic_ok(
                    &nums,
                    val,
                    meaning,
                    resolved_kind,
                    ctx.quote_slice,
                    ctx.layout,
                );
            }
            false
        }
        VariantColumns::MultiVariant {
            total,
            target,
            shared_prefix_groups,
        } => {
            if total == 0 || target >= total {
                return false;
            }
            // Multi-line row-major subrows (e.g. `4.5 V 21 21 MHz\n6 V 25 25`):
            // when each line carries a full `total`-multiple of values, evaluate
            // `target`'s column on each subrow line independently.
            if shared_prefix_groups == 0 {
                let mut line_groups: Vec<Vec<Decimal>> = Vec::new();
                let mut prev_line: Option<usize> = None;
                for &(_, orig_line, v) in &entries {
                    if prev_line == Some(orig_line)
                        && let Some(last) = line_groups.last_mut()
                    {
                        last.push(v);
                    } else {
                        line_groups.push(vec![v]);
                        prev_line = Some(orig_line);
                    }
                }
                if line_groups.len() >= 2
                    && line_groups
                        .iter()
                        .all(|lg| lg.len() >= total && lg.len().is_multiple_of(total))
                {
                    return line_groups.iter().any(|lg| {
                        let chunk = lg.len() / total;
                        let variant_slice = &lg[target * chunk..(target + 1) * chunk];
                        variant_slice.contains(&val)
                            && single_slice_semantic_ok(
                                variant_slice,
                                val,
                                meaning,
                                resolved_kind,
                                ctx.quote_slice,
                                ctx.layout,
                            )
                    });
                }
            }
            if shared_prefix_groups > 0 {
                let num_variants = total.saturating_sub(shared_prefix_groups);
                if num_variants == 0 || target < shared_prefix_groups {
                    return false;
                }
                let variant_idx = target - shared_prefix_groups;
                let allow_prefix = conditions_mention_25c(ctx.conditions);
                if nums.len() >= total && nums.len().is_multiple_of(total) {
                    let chunk = nums.len() / total;
                    let variant_slice = &nums[target * chunk..(target + 1) * chunk];
                    if variant_slice.contains(&val)
                        && single_slice_semantic_ok(
                            variant_slice,
                            val,
                            meaning,
                            resolved_kind,
                            ctx.quote_slice,
                            ctx.layout,
                        )
                    {
                        return true;
                    }
                    if allow_prefix {
                        let prefix_slice = &nums[0..shared_prefix_groups * chunk];
                        if prefix_slice.contains(&val)
                            && single_slice_semantic_ok(
                                prefix_slice,
                                val,
                                meaning,
                                resolved_kind,
                                ctx.quote_slice,
                                ctx.layout,
                            )
                        {
                            return true;
                        }
                    }
                    return false;
                }
                // Uneven leading `TA = 25°C` group (e.g. `[typ, max, sn54, sn74]`):
                // take the last `per_variant * num_variants` entries for the variants
                // and the leading `prefix_len` entries for `TA = 25°C`.
                for per_variant in [1usize, 2, 3] {
                    if let Some(prefix_len) = nums.len().checked_sub(per_variant * num_variants)
                        && (1..=3 * shared_prefix_groups).contains(&prefix_len)
                        && prefix_len >= per_variant * shared_prefix_groups
                    {
                        let v_start = prefix_len + variant_idx * per_variant;
                        let variant_slice = &nums[v_start..v_start + per_variant];
                        if variant_slice.contains(&val)
                            && single_slice_semantic_ok(
                                variant_slice,
                                val,
                                meaning,
                                resolved_kind,
                                ctx.quote_slice,
                                ctx.layout,
                            )
                        {
                            return true;
                        }
                        if allow_prefix {
                            let prefix_slice = &nums[0..prefix_len];
                            if prefix_slice.contains(&val)
                                && single_slice_semantic_ok(
                                    prefix_slice,
                                    val,
                                    meaning,
                                    resolved_kind,
                                    ctx.quote_slice,
                                    ctx.layout,
                                )
                            {
                                return true;
                            }
                        }
                        return false;
                    }
                }
                return false;
            }
            if nums.len() < total || !nums.len().is_multiple_of(total) {
                return false;
            }
            let chunk = nums.len() / total;
            let variant_slice = &nums[target * chunk..(target + 1) * chunk];
            if !variant_slice.contains(&val) {
                return false;
            }
            single_slice_semantic_ok(
                variant_slice,
                val,
                meaning,
                resolved_kind,
                ctx.quote_slice,
                ctx.layout,
            )
        }
        VariantColumns::Single => {
            // Multi-line conditioned subrows (e.g. `VCC = 3.3 V ± 0.3 V 4\nmA\nVCC = 5 V ± 0.5 V 8`
            // or `IO = 100 mA 1.00 1.15 V\nIO = 800 mA 1.10 1.2`): when each line
            // carrying values has its own inline `=` condition assignment, evaluate
            // `single_slice_semantic_ok` per subrow line (preferring subrows that
            // match the declared `=` conditions) so values from different condition
            // subrows are never paired as `[Min, Max]`.
            let mut line_groups: Vec<(usize, Vec<Decimal>)> = Vec::new();
            for &(_, orig_line, v) in &entries {
                if let Some(last) = line_groups.last_mut()
                    && last.0 == orig_line
                {
                    last.1.push(v);
                } else {
                    line_groups.push((orig_line, vec![v]));
                }
            }
            if line_groups.len() >= 2 {
                let (tokens, tok_lines) =
                    tokenize_with_lines(ctx.quote_slice, ctx.quote_start, ctx.line_starts);
                let line_texts: Vec<String> = line_groups
                    .iter()
                    .map(|&(orig_line, _)| {
                        let mut s = String::new();
                        for (&tok, &tl) in tokens.iter().zip(tok_lines.iter()) {
                            if tl == orig_line {
                                if !s.is_empty() {
                                    s.push(' ');
                                }
                                s.push_str(tok);
                            }
                        }
                        s
                    })
                    .collect();
                if line_texts.iter().all(|lt| lt.contains('=')) {
                    let eq_conds: Vec<String> = ctx
                        .conditions
                        .iter()
                        .filter(|c| c.contains('='))
                        .map(|c| compact_condition(c.trim().trim_start_matches('@').trim()))
                        .filter(|c| !c.is_empty())
                        .collect();
                    let scores: Vec<usize> = line_texts
                        .iter()
                        .map(|lt| {
                            let cl = compact_condition(lt);
                            eq_conds
                                .iter()
                                .filter(|ec| cl.contains(ec.as_str()))
                                .count()
                        })
                        .collect();
                    let best_score = scores.iter().copied().max().unwrap_or(0);
                    return line_groups
                        .iter()
                        .zip(line_texts.iter())
                        .zip(scores.iter())
                        .any(|(((_, lg), lt), &score)| {
                            score == best_score
                                && lg.contains(&val)
                                && single_slice_semantic_ok(
                                    lg,
                                    val,
                                    meaning,
                                    resolved_kind,
                                    lt,
                                    ctx.layout,
                                )
                        });
                }
            }
            single_slice_semantic_ok(
                &nums,
                val,
                meaning,
                resolved_kind,
                ctx.quote_slice,
                ctx.layout,
            )
        }
    }
}

/// True when `left` ends with a condition assignment (`<SYM> =` or `<SYM> @`,
/// e.g. `VIN = `, `IOUT = `, `TA = `, `fR = `) whose left-hand symbol is not
/// the rating's own printed label (preserving symbol case so `FR` and `fR` stay
/// distinct) or explicitly appears as a condition assignment in `conditions`.
fn is_condition_rhs(left: &str, norm_label: &str, conditions: &[String]) -> bool {
    let trimmed = left.trim_end();
    let Some(before_op) = trimmed
        .strip_suffix('=')
        .or_else(|| trimmed.strip_suffix('@'))
    else {
        return false;
    };
    let lhs = before_op
        .split_whitespace()
        .next_back()
        .map(|t| t.trim_matches(['(', ')', '[', ']', ',', ';', ':', '@']))
        .unwrap_or("");
    if lhs.is_empty() {
        return true;
    }
    if conditions.iter().any(|c| {
        c.split('=').next().is_some_and(|cond_lhs| {
            c.contains('=')
                && cond_lhs
                    .split_whitespace()
                    .next_back()
                    .map(|t| t.trim_matches(['(', ')', '[', ']', ',', ';', ':', '@']))
                    .is_some_and(|sym| sym == lhs)
        })
    }) {
        return true;
    }
    let label_last = norm_label
        .split_whitespace()
        .next_back()
        .map(|t| t.trim_matches(['(', ')', '[', ']', ',', ';', ':']))
        .unwrap_or("");
    lhs != label_last
}

fn is_grade_qualifier_word(word: &str) -> bool {
    let clean = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "version"
            | "versions"
            | "grade"
            | "grades"
            | "variant"
            | "variants"
            | "option"
            | "options"
            | "commercial"
            | "industrial"
            | "automotive"
            | "extended"
            | "military"
    )
}

fn is_non_ambient_thermal_line(line: &str) -> bool {
    line.split_whitespace().any(|w| {
        let clean = w
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        matches!(
            clean.as_str(),
            "storage" | "junction" | "case" | "lead" | "solder" | "soldering" | "tstg" | "tj"
        )
    })
}

struct QuoteCtx<'a> {
    line: &'a str,
    quote_line_offset: usize,
    quote_start: usize,
    quote_end: usize,
    page_lines: &'a [&'a str],
    quote_line: usize,
}

/// Up to 6 tokens from the clause immediately preceding `quote` (on `quote_line`
/// after the last comma/semicolon/period, or the tail of `quote_line - 1` after
/// the last comma/semicolon/period when `quote_line` has no clause break before
/// `quote` and the previous line does not end a completed sentence).
fn preceding_clause_tokens(ctx: &QuoteCtx<'_>) -> Vec<String> {
    let before_on_line = ctx
        .line
        .get(ctx.quote_line_offset..ctx.quote_start)
        .unwrap_or("");
    let mut tokens: Vec<String> = Vec::new();
    if before_on_line.contains([',', ';', '.']) {
        let tail = before_on_line
            .rsplit_once([',', ';', '.'])
            .map_or(before_on_line, |(_, t)| t);
        tokens.extend(tail.split_whitespace().map(str::to_string));
    } else {
        if let Some(prev_line) = ctx
            .quote_line
            .checked_sub(1)
            .and_then(|i| ctx.page_lines.get(i))
        {
            let prev_raw = prev_line.trim();
            if !prev_raw.is_empty() && !prev_raw.ends_with(['.', ';', ':', '!', '?']) {
                let prev_norm = normalize_evidence(prev_raw);
                let prev_tail = prev_norm
                    .rsplit_once([',', ';', '.'])
                    .map_or(prev_norm.as_str(), |(_, t)| t);
                tokens.extend(prev_tail.split_whitespace().map(str::to_string));
            }
        }
        tokens.extend(before_on_line.split_whitespace().map(str::to_string));
    }
    if tokens.len() > 6 {
        let drop = tokens.len() - 6;
        tokens.drain(..drop);
    }
    tokens
}

/// Reject selecting one hardware grade/version option (e.g.
/// `105 °C version: –40 ~ 105 °C` or `Industrial Plus –40 +105 °C`) without
/// direct MPN evidence on the line, or selecting a temperature range when
/// adjacent lines in the same paragraph list competing operating-temperature
/// ranges with different bounds and no direct MPN match.
fn unqualified_grade_variant_ok(
    row: &Rating,
    norm_value: &str,
    ctx: &QuoteCtx<'_>,
    mpn: &str,
) -> bool {
    let quote_slice = ctx
        .line
        .get(ctx.quote_start..ctx.quote_end)
        .unwrap_or(ctx.line);
    if quote_slice.split_whitespace().any(|w| matches_mpn(w, mpn)) {
        return true;
    }
    if quote_slice
        .split_whitespace()
        .any(|w| is_competing_wildcard_family(w, mpn))
    {
        return false;
    }
    let preceding = preceding_clause_tokens(ctx);
    if preceding.iter().any(|w| matches_mpn(w, mpn)) {
        return true;
    }
    if preceding
        .iter()
        .any(|w| is_competing_wildcard_family(w, mpn))
    {
        return false;
    }
    if ctx.line.split_whitespace().any(|w| matches_mpn(w, mpn)) {
        return true;
    }
    if row.label.split_whitespace().any(is_grade_qualifier_word)
        || ctx.line.split_whitespace().any(is_grade_qualifier_word)
    {
        return false;
    }
    let Some((lo, hi, unit)) = parse_range_endpoints(norm_value) else {
        return true;
    };
    let is_temp = unit == "°C";
    let competes_with_sibling = |idx: usize| -> bool {
        let sib = normalize_evidence(ctx.page_lines[idx]);
        if sib.is_empty() || sib.split_whitespace().any(|w| matches_mpn(w, mpn)) {
            return false;
        }
        let has_grade_word = sib.split_whitespace().any(is_grade_qualifier_word);
        if !has_grade_word && (!is_temp || is_non_ambient_thermal_line(&sib)) {
            return false;
        }
        let nums = extract_range_row_numbers(&sib, 0, &[], unit);
        if nums.len() >= 2 {
            let sib_lo = nums[0];
            let sib_hi = nums[nums.len() - 1];
            if sib_lo < sib_hi && (sib_lo != lo || sib_hi != hi) {
                return true;
            }
        }
        false
    };
    let mut up = ctx.quote_line;
    let mut steps = 0usize;
    while up > 0 && steps < 4 {
        up -= 1;
        if ctx.page_lines[up].trim().is_empty() {
            break;
        }
        if competes_with_sibling(up) {
            return false;
        }
        steps += 1;
    }
    let mut down = ctx.quote_line + 1;
    steps = 0;
    while down < ctx.page_lines.len() && steps < 4 {
        if ctx.page_lines[down].trim().is_empty() {
            break;
        }
        if competes_with_sibling(down) {
            return false;
        }
        down += 1;
        steps += 1;
    }
    true
}

/// True when `left` ends with a unary sign or comparison operator that forbids
/// matching an unsigned token directly after it. ASCII `-` and en/figure dashes
/// (`–`/`‒`) count as unary negative signs only when immediately adjacent to the
/// number (no intervening whitespace, so empty-column table dashes like ` - 1.65`
/// do not falsely negate `1.65`), whereas mathematical minus (`\u{2212}`) also
/// blocks spaced negative values like `Output − 3.3 V` unless preceded by a digit
/// as a range separator (`3.0 − 5.5 V`).
fn has_blocking_left_sign(left: &str, signed: bool, meaning: &str) -> bool {
    let trimmed = left.trim_end();
    if trimmed.ends_with('±') {
        return true;
    }
    if trimmed.ends_with(['<', '≤']) && meaning != "maximum_limit" {
        return true;
    }
    if trimmed.ends_with(['>', '≥']) && meaning != "minimum_rating" {
        return true;
    }
    if left.ends_with(['+', '-', '\u{2212}', '\u{2013}', '\u{2012}']) {
        return true;
    }
    if !signed {
        if trimmed.ends_with('+') {
            return true;
        }
        if let Some(before_minus) = trimmed.strip_suffix('\u{2212}') {
            let preceded_by_digit = before_minus
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_digit());
            if !preceded_by_digit {
                return true;
            }
        }
    }
    false
}

fn valid_unit_right_boundary(rest: &str) -> bool {
    !rest.starts_with(char::is_alphanumeric)
        && !rest.starts_with(['/', '%', '°'])
        && !rest.trim_start().starts_with(['<', '>', '≤', '≥'])
}

fn strip_optional_ac_dc_suffix<'a>(unit: &str, right: &'a str) -> Option<&'a str> {
    if matches!(unit, "V" | "A") {
        for suffix in ["dc", "DC", "ac", "AC"] {
            if let Some(rest) = right.strip_prefix(suffix) {
                return Some(rest);
            }
        }
    }
    None
}

/// Check that a token appears in `haystack` starting at or after `from` with
/// safe numeric/unit boundaries so `13.3` never matches `3.3`, `− 3.3` never
/// matches `3.3`, `VIN = 4.3V` never matches `4.3`, and `Vpp` / `mV` never
/// match `V`, while permitting attached units (`48V` for `48 V`) and `dc`/`ac`
/// suffixes on `V`/`A` (`12 Vdc` for `12 V`).
#[allow(clippy::too_many_arguments)]
fn find_bounded_token(
    haystack: &str,
    token: &str,
    from: usize,
    is_unit: bool,
    expected_unit: Option<&str>,
    meaning: &str,
    norm_label: &str,
    conditions: &[String],
) -> Option<usize> {
    let mut cursor = from;
    while let Some(rel) = haystack.get(cursor..)?.find(token) {
        let start = cursor + rel;
        let end = start + token.len();
        let left = &haystack[..start];
        let right = &haystack[end..];
        let signed = token.starts_with(['+', '-', '\u{2212}', '\u{2013}', '\u{2012}', '±'])
            || token.starts_with("+/-");
        let dot_prefix = left.trim_end().ends_with('.') && !left.trim_end().ends_with("..");
        let left_ok = if is_unit {
            !left.ends_with(char::is_alphabetic)
        } else {
            !left.ends_with(char::is_alphanumeric)
                && !dot_prefix
                && !has_blocking_left_sign(left, signed, meaning)
                && !is_condition_rhs(left, norm_label, conditions)
        };
        let (right_ok, match_end) = if is_unit {
            if valid_unit_right_boundary(right) {
                (true, end)
            } else if let Some(after_suffix) = strip_optional_ac_dc_suffix(token, right)
                && valid_unit_right_boundary(after_suffix)
            {
                (true, end + (right.len() - after_suffix.len()))
            } else {
                (false, end)
            }
        } else {
            let standard_right_ok = !right.starts_with(char::is_alphanumeric)
                && !right.starts_with('.')
                && !right.starts_with(['/', '%'])
                && !right.trim_start().starts_with(['<', '>', '≤', '≥']);
            let attached_unit_ok = expected_unit
                .filter(|u| !u.is_empty())
                .and_then(|u| {
                    right.strip_prefix(u).map(|after_u| {
                        valid_unit_right_boundary(after_u)
                            || strip_optional_ac_dc_suffix(u, after_u)
                                .is_some_and(valid_unit_right_boundary)
                    })
                })
                .unwrap_or(false);
            (standard_right_ok || attached_unit_ok, end)
        };
        if left_ok && right_ok {
            return Some(match_end);
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        cursor = start + step;
    }
    None
}

/// Fallback for merged-cell table rows (e.g. `Dropout Voltage IO = 100 mA 1.00 1.15 V
/// IO = 800 mA 1.10 1.2`) where the row's unit `V` appears earlier inside `quote_start..quote_end`.
/// Ensures no conflicting unit follows `after_num` and excludes condition assignments
/// like `Vin = 5 V` or `IO = 100 mA`.
fn find_earlier_merged_unit(
    line: &str,
    quote_start: usize,
    after_num: usize,
    quote_end: usize,
    unit: &str,
) -> Option<usize> {
    let tail = line.get(after_num..quote_end)?;
    let tail_tokens: Vec<&str> = tail.split_whitespace().collect();
    for (j, &tok) in tail_tokens.iter().enumerate() {
        if parse_bare_decimal(tok).is_some()
            || tok.ends_with('%')
            || is_paren_footnote_token(tok)
            || matches!(
                tok,
                "/" | "~"
                    | "\u{ff5e}"
                    | ".."
                    | "..."
                    | "\u{2026}"
                    | "-"
                    | "--"
                    | "\u{2012}"
                    | "\u{2013}"
                    | "\u{2014}"
                    | "\u{2212}"
                    | "\u{00b1}"
                    | "N/A"
                    | "n/a"
            )
        {
            continue;
        }
        if tok.contains('=')
            || tail_tokens
                .get(j + 1)
                .is_some_and(|next| is_condition_operator(next) || next.starts_with('='))
        {
            break;
        }
        // A different unit (or number+unit) directly follows `after_num`: do not steal an earlier unit.
        return None;
    }
    let before = line.get(quote_start..after_num)?;
    let before_tokens: Vec<&str> = before.split_whitespace().collect();
    if before_tokens.is_empty() {
        return None;
    }
    // Exclude the matched number itself at the tail of `before_tokens`.
    let search_end = before_tokens.len().saturating_sub(1);
    has_earlier_merged_unit_token(&before_tokens, search_end, unit).then_some(after_num)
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
    meaning: &str,
    norm_label: &str,
    conditions: &[String],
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
            let signed = value.starts_with(['+', '-', '\u{2212}', '\u{2013}', '\u{2012}', '±'])
                || value.starts_with("+/-");
            let dot_prefix = left.trim_end().ends_with('.') && !left.trim_end().ends_with("..");
            let left_ok = !left.ends_with(char::is_alphanumeric)
                && !dot_prefix
                && !has_blocking_left_sign(left, signed, meaning)
                && !is_condition_rhs(left, norm_label, conditions);
            let right_ok = !right.starts_with(char::is_alphanumeric)
                && !right.starts_with(['/', '%', '°'])
                && !right.trim_start().starts_with(['<', '>', '≤', '≥']);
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
        let low_expected_unit = if !low_unit.is_empty() { low_unit } else { unit };
        let after_low = find_bounded_token(
            line,
            low_num,
            quote_start,
            false,
            Some(low_expected_unit),
            meaning,
            norm_label,
            conditions,
        )
        .or_else(|| {
            find_bounded_token(
                line,
                low_clean,
                quote_start,
                false,
                Some(low_expected_unit),
                meaning,
                norm_label,
                conditions,
            )
        })
        .filter(|&e| e <= quote_end)?;
        let after_low_unit = if !low_unit.is_empty() {
            find_bounded_token(
                line, low_unit, after_low, true, None, meaning, norm_label, conditions,
            )
            .filter(|&e| e <= quote_end)?
        } else {
            after_low
        };
        let after_high = find_bounded_token(
            line,
            high_num,
            after_low_unit,
            false,
            Some(unit),
            meaning,
            norm_label,
            conditions,
        )
        .or_else(|| {
            find_bounded_token(
                line,
                high_clean,
                after_low_unit,
                false,
                Some(unit),
                meaning,
                norm_label,
                conditions,
            )
        })
        .filter(|&e| e <= quote_end)?;
        let after_unit = find_bounded_token(
            line, unit, after_high, true, None, meaning, norm_label, conditions,
        )
        .filter(|&e| e <= quote_end)
        .or_else(|| find_earlier_merged_unit(line, quote_start, after_high, quote_end, unit))?;
        // Return an empty value span so `cited` still inspects every token inside `quote`
        // (rejecting wrong variant codes such as AP2112-1.8 inside the quote).
        return Some((after_unit, after_unit));
    }

    let (num, unit) = split_number_unit(value)?;
    if unit.is_empty() {
        return None;
    }
    let after_num = find_bounded_token(
        line,
        num,
        quote_start,
        false,
        Some(unit),
        meaning,
        norm_label,
        conditions,
    )
    .filter(|&e| e <= quote_end)?;
    let after_unit = find_bounded_token(
        line, unit, after_num, true, None, meaning, norm_label, conditions,
    )
    .filter(|&e| e <= quote_end)
    .or_else(|| find_earlier_merged_unit(line, quote_start, after_num, quote_end, unit))?;
    Some((after_unit, after_unit))
}

fn is_bare_number_token(word: &str) -> bool {
    let clean = word.trim_matches(['(', ')', ',', ';', ':', '[', ']']);
    if clean.is_empty() {
        return false;
    }
    let clean = clean.strip_suffix('%').unwrap_or(clean);
    let rest = clean
        .strip_prefix(['*', '×', '+', '-', '\u{2212}', '\u{2013}', '\u{2012}', '±'])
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

fn is_short_cond_symbol(sym: &str) -> bool {
    let clean = sym.trim_matches(['(', ')', '[', ']', ',', ';', ':', '@']);
    (1..=12).contains(&clean.len())
        && clean
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '(' | ')' | '\''))
}

fn is_valid_inline_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.chars().count() <= 8
        && !unit.chars().any(|c| c.is_ascii_digit())
        && unit
            .chars()
            .all(|c| c.is_alphabetic() || matches!(c, '°' | 'Ω' | 'µ' | 'μ' | '/' | '%' | '·'))
}

/// True if an inline `<SYM> = <NUM><UNIT>` fragment contradicts a declared
/// condition on the same symbol in `conditions`.
fn inline_condition_contradicts(sym: &str, rhs_clean: &str, conditions: &[String]) -> bool {
    let sym_clean = sym
        .trim_matches(['(', ')', '[', ']', ',', ';', ':', '@'])
        .to_ascii_lowercase();
    if sym_clean.is_empty() {
        return false;
    }
    let rhs_nums = numeric_tokens(rhs_clean);
    if rhs_nums.is_empty() {
        return false;
    }
    for cond in conditions {
        let Some((lhs, rhs)) = cond.split_once('=') else {
            continue;
        };
        let cond_sym = lhs
            .split_whitespace()
            .next_back()
            .map(|t| t.trim_matches(['(', ')', '[', ']', ',', ';', ':', '@']))
            .unwrap_or("")
            .to_ascii_lowercase();
        if cond_sym == sym_clean {
            let cond_nums = numeric_tokens(rhs);
            if !cond_nums.is_empty() && !rhs_nums.iter().all(|n| cond_nums.contains(n)) {
                return true;
            }
        }
    }
    false
}

/// True when `words[idx]` inside `row.quote` is part of an inline
/// `<SYM> = <NUM><UNIT>` test-condition fragment (e.g. `=2kΩ, CL = 100 pF`,
/// `RL = 2kΩ`, `CL = 100pF`, `V1 = 5 V`) that does not contradict `conditions`.
fn is_inline_quote_condition_word(words: &[&str], idx: usize, conditions: &[String]) -> bool {
    let word = words[idx];
    // Case 1: token contains `=` (e.g. `=2kΩ,`, `RL=2kΩ,`, `CL=100pF`, `VIN=5V`).
    if let Some((lhs_raw, rhs_raw)) = word.split_once('=') {
        let lhs = if !lhs_raw.trim().is_empty() {
            lhs_raw.trim()
        } else if idx > 0 {
            words[idx - 1].trim()
        } else {
            ""
        };
        if !lhs.is_empty() && !is_short_cond_symbol(lhs) {
            return false;
        }
        let rhs_clean = rhs_raw.trim_matches([',', ';', ')', ']', '.']);
        if let Some((num, unit)) = split_number_unit(rhs_clean)
            && parse_bare_decimal(num).is_some()
            && (unit.is_empty() || is_valid_inline_unit(unit))
        {
            return !inline_condition_contradicts(lhs, rhs_clean, conditions);
        }
        return false;
    }
    // Case 2: `<NUM><UNIT>` directly following `=` / `<SYM>=` (e.g. `RL = 2kΩ,`).
    if idx > 0 {
        let prev = words[idx - 1];
        if prev == "=" || prev.ends_with('=') {
            let lhs = prev.trim_end_matches('=').trim();
            let sym = if !lhs.is_empty() {
                lhs
            } else if idx >= 2 {
                words[idx - 2].trim()
            } else {
                ""
            };
            let rhs_clean = word.trim_matches([',', ';', ')', ']', '.']);
            if let Some((num, unit)) = split_number_unit(rhs_clean)
                && parse_bare_decimal(num).is_some()
                && is_valid_inline_unit(unit)
                && (sym.is_empty() || is_short_cond_symbol(sym))
            {
                return !inline_condition_contradicts(sym, rhs_clean, conditions);
            }
        }
    }
    // Case 3: LHS symbol containing a digit (e.g. `R1`, `C1`, `V1`) directly before `=`.
    if is_short_cond_symbol(word)
        && let Some(&next) = words.get(idx + 1)
    {
        if next == "=" {
            if let Some(&rhs_tok) = words.get(idx + 2) {
                let rhs_clean = rhs_tok.trim_matches([',', ';', ')', ']', '.']);
                if let Some((num, unit)) = split_number_unit(rhs_clean)
                    && parse_bare_decimal(num).is_some()
                    && (unit.is_empty() || is_valid_inline_unit(unit))
                {
                    return !inline_condition_contradicts(word, rhs_clean, conditions);
                }
            }
        } else if let Some(rhs_raw) = next.strip_prefix('=') {
            let rhs_clean = rhs_raw.trim_matches([',', ';', ')', ']', '.']);
            if let Some((num, unit)) = split_number_unit(rhs_clean)
                && parse_bare_decimal(num).is_some()
                && (unit.is_empty() || is_valid_inline_unit(unit))
            {
                return !inline_condition_contradicts(word, rhs_clean, conditions);
            }
        }
    }
    false
}

/// True when `words[idx]` is the tail of a split bus/protocol token such as
/// `I\n2C` -> `I 2C` (`i2c`), `I 2S` (`i2s`), `RS 232` (`rs232`), `RS 485`
/// (`rs485`), or matches the `compact_condition` of a declared condition.
fn is_split_bus_token(words: &[&str], idx: usize, conditions: &[String]) -> bool {
    let Some(prev) = idx.checked_sub(1).and_then(|p| words.get(p)) else {
        return false;
    };
    let prev_clean = prev.trim_matches(['(', ')', '[', ']', ',', ';', ':', '.']);
    let cur_clean = words[idx].trim_matches(['(', ')', '[', ']', ',', ';', ':', '.']);
    let prev_len = prev_clean.chars().count();
    if prev_len == 0
        || prev_len > 2
        || !prev_clean.chars().all(|c| c.is_ascii_alphabetic())
        || cur_clean.is_empty()
    {
        return false;
    }
    let joined = compact_condition(&format!("{prev_clean}{cur_clean}"));
    if matches!(joined.as_str(), "i2c" | "i2s" | "rs232" | "rs485") {
        return true;
    }
    if prev_len == 1 {
        return conditions.iter().any(|c| {
            let cc = compact_condition(c);
            !cc.is_empty() && cc.contains(&joined)
        });
    }
    false
}

/// True when a declared `<COL> = <VAL>` condition (e.g. `VCC = 6 V`) is
/// satisfied by a standalone `<COL>` column header in the table header block
/// above the row together with an unbound, safely-bounded `<VAL>` printed on
/// `line` (e.g. `PARAMETER TEST CONDITIONS VCC` + `ICC VI = VCC or 0, IO = 0 6 V 8 160 80 μA`).
fn condition_matches_header_column(
    compact_cond: &str,
    line: &str,
    page_lines: &[&str],
    header_line: Option<usize>,
) -> bool {
    let Some(hdr_idx) = header_line else {
        return false;
    };
    let Some((lhs, rhs)) = compact_cond.split_once('=') else {
        return false;
    };
    if lhs.is_empty()
        || lhs.len() > 12
        || rhs.is_empty()
        || rhs.contains('=')
        || !lhs.as_bytes()[0].is_ascii_alphabetic()
        || !lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || !rhs.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }

    // 1. Verify `lhs` appears as a standalone column header token (not part of
    //    an assignment like `TA = 25°C`) in the table header block at or within
    //    4 non-empty non-prose lines above `hdr_idx`.
    let floor = hdr_idx.saturating_sub(12);
    let mut seen_above = 0usize;
    let mut header_has_col = false;
    for h_idx in (floor..=hdr_idx).rev() {
        let h_line = page_lines[h_idx].trim();
        if h_line.is_empty() {
            continue;
        }
        let h_tokens: Vec<&str> = h_line.split_whitespace().collect();
        if h_idx < hdr_idx {
            seen_above += 1;
            if seen_above > 4 || is_header_prose_line(h_line, &h_tokens) {
                break;
            }
        }
        for (t_idx, &raw) in h_tokens.iter().enumerate() {
            if raw.contains(['=', '<', '>', '≤', '≥']) {
                continue;
            }
            let prev_op = t_idx > 0 && is_condition_operator(h_tokens[t_idx - 1]);
            let next_op = h_tokens
                .get(t_idx + 1)
                .is_some_and(|n| is_condition_operator(n) || n.starts_with('='));
            if prev_op || next_op {
                continue;
            }
            let clean = strip_trailing_footnote(raw.trim_matches([',', ';', ':', '(', ')']))
                .trim_matches(['(', ')']);
            if clean.eq_ignore_ascii_case(lhs) {
                header_has_col = true;
                break;
            }
        }
        if header_has_col {
            break;
        }
    }
    if !header_has_col {
        return false;
    }

    // 2. Verify `rhs` appears on `line` with safe numeric/unit boundaries and
    //    is not already bound to another `<SYM> =` assignment.
    let mut compact_line = String::with_capacity(line.len());
    let mut spans: Vec<(usize, usize, usize)> = Vec::with_capacity(line.len());
    for (orig_start, ch) in line.char_indices() {
        if ch.is_whitespace() {
            continue;
        }
        let orig_end = orig_start + ch.len_utf8();
        let norm = if matches!(ch, '\u{2212}' | '\u{2013}' | '\u{2012}') {
            '-'
        } else {
            ch.to_ascii_lowercase()
        };
        let c_pos = compact_line.len();
        compact_line.push(norm);
        spans.push((c_pos, orig_start, orig_end));
    }
    let rhs_signed = rhs.starts_with(['+', '-', '±']);
    let mut search = 0usize;
    while let Some(rel) = compact_line.get(search..).and_then(|s| s.find(rhs)) {
        let c_start = search + rel;
        let c_end = c_start + rhs.len();
        if let Ok(first_i) = spans.binary_search_by_key(&c_start, |&(cp, _, _)| cp) {
            let last_i = spans[first_i..]
                .iter()
                .take_while(|&&(cp, _, _)| cp < c_end)
                .count()
                .checked_sub(1)
                .map(|d| first_i + d);
            if let Some(last_i) = last_i {
                let orig_start = spans[first_i].1;
                let orig_end = spans[last_i].2;
                let left = &line[..orig_start];
                let right = &line[orig_end..];
                let left_trimmed = left.trim_end();
                let dot_prefix = left_trimmed.ends_with('.') && !left_trimmed.ends_with("..");
                let bound_to_other_sym = left_trimmed.ends_with(['=', '@']);
                let left_sign_block = !rhs_signed
                    && (left.ends_with(['+', '-', '\u{2212}', '\u{2013}', '\u{2012}'])
                        || left_trimmed.ends_with('±'));
                let left_ok = !left.ends_with(char::is_alphanumeric)
                    && !dot_prefix
                    && !bound_to_other_sym
                    && !left_sign_block;
                let right_ok = !right.starts_with(char::is_alphanumeric)
                    && !right.starts_with(['.', '/', '%', '°']);
                if left_ok && right_ok {
                    return true;
                }
            }
        }
        let step = compact_line[c_start..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        search = c_start + step;
    }
    false
}

// Check boundaries on the source itself, so a truncated quote cannot
// turn -13.3 V into 3.3 V or 500 mAh into 500 mA, while supporting signed,
// ranged, condition-dependent and Min/Typ/Max table rows (including lines
// wrapped within the same paragraph).
#[cfg(test)]
fn cited(row: &Rating, page: &str, mpn: &str) -> bool {
    cite_check(row, page, mpn).is_ok()
}

#[cfg(test)]
fn cite_check(row: &Rating, page: &str, mpn: &str) -> Result<(), &'static str> {
    let norm_page = NormalizedPage::new(page);
    let mut layout_cache = BTreeMap::new();
    cite_check_normalized(row, row.page, &norm_page, mpn, &mut layout_cache)
}

fn cite_check_normalized(
    row: &Rating,
    page_num: u32,
    norm_page: &NormalizedPage<'_>,
    mpn: &str,
    layout_cache: &mut BTreeMap<(u32, usize), ColumnLayout>,
) -> Result<(), &'static str> {
    if row_has_private_use(row) {
        return Err("contains unreadable private-use characters");
    }
    let norm_label = normalize_evidence(&row.label);
    let norm_value = normalize_evidence(&row.value);
    let norm_quote = normalize_evidence(&row.quote);
    let Some(resolved_kind) = allowed_field(&row.field, &row.meaning, &row.kind, &row.label) else {
        return Err("unsupported field/meaning/kind combination");
    };
    if norm_label.is_empty()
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
        return Err("invalid label, value, or quote shape");
    }

    let cond_numbers: Vec<String> = row
        .conditions
        .iter()
        .flat_map(|c| numeric_tokens(c))
        .collect();
    let value_numbers: Vec<String> = numeric_tokens(&norm_value);
    let compact_conds: Vec<String> = row
        .conditions
        .iter()
        .map(|c| compact_condition(c.trim().trim_start_matches('@').trim()))
        .filter(|c| !c.is_empty())
        .collect();

    let page_lines = norm_page.raw_lines.as_slice();
    let mut best_reason: &'static str = "quote not found on cited page";
    let mut best_rank: u8 = 0;

    let mut eval_window =
        |buf: &WindowBuf, best_rank: &mut u8, best_reason: &mut &'static str| -> WindowVerdict {
            let mut note_fail = |rank: u8, reason: &'static str| {
                if rank > *best_rank {
                    *best_rank = rank;
                    *best_reason = reason;
                }
            };
            let line = buf.text.as_str();
            let Some(quote_start) = line.find(&norm_quote) else {
                return WindowVerdict::Continue;
            };
            let quote_end = quote_start + norm_quote.len();
            // Reject alternative choice slashes ("3.3 V / 5 V"); compound units
            // like "V/µs" have no spaces around '/'. Only permit spaced numeric
            // slashes when claiming a continuous [min, max] range whose endpoints
            // strictly enclose every slashed typical value (e.g. `1.62 1.8 / 3.3 3.63 V`).
            if line.contains(" / ") && !slash_alternatives_within_range(&norm_value, line) {
                note_fail(1, "ambiguous slash-separated alternatives on line");
                return WindowVerdict::BreakRun;
            }
            let Some((val_start, val_end)) = match_value_on_line(
                &norm_value,
                &norm_quote,
                line,
                quote_start,
                &row.meaning,
                &norm_label,
                &row.conditions,
            ) else {
                note_fail(2, "value or unit not matched inside quote");
                return WindowVerdict::BreakRun;
            };
            let (quote_line_offset, quote_line) = buf
                .line_starts
                .iter()
                .rev()
                .find(|&&(offset, _)| offset <= quote_start)
                .copied()
                .unwrap_or((0, 0));
            let layout = *layout_cache
                .entry((page_num, quote_line))
                .or_insert_with(|| detect_column_layout(page_lines, quote_line, mpn));
            let quote_slice = &line[quote_start..quote_end];
            let quote_tokens: Vec<&str> = quote_slice.split_whitespace().collect();
            let inline_variants = detect_inline_variant_layout(&quote_tokens, mpn);
            let col_ctx = ColumnCheckCtx {
                quote_slice,
                quote_start,
                line_starts: &buf.line_starts,
                layout,
                conditions: &row.conditions,
                inline_variants: inline_variants.as_ref(),
            };
            if !range_bounds_ok(&norm_value, &col_ctx)
                || !single_value_column_ok(&norm_value, &row.meaning, resolved_kind, &col_ctx)
            {
                note_fail(3, "value does not match table column or variant");
                return WindowVerdict::BreakRun;
            }
            let allowed_inline_variants: Vec<&str> = inline_variants
                .as_ref()
                .map(|iv| {
                    iv.tok_indices
                        .iter()
                        .filter_map(|&idx| quote_tokens.get(idx))
                        .map(|t| t.trim_matches(['(', ')', ':', ',', ';', '[', ']']))
                        .collect()
                })
                .unwrap_or_default();
            let quote_ctx = QuoteCtx {
                line,
                quote_line_offset,
                quote_start,
                quote_end,
                page_lines,
                quote_line,
            };
            if !unqualified_grade_variant_ok(row, &norm_value, &quote_ctx, mpn) {
                note_fail(4, "unqualified temperature/grade variant without MPN match");
                return WindowVerdict::Continue;
            }
            // Every declared condition must be supported by the source line
            // (or, for `<COL> = <VAL>` where `<COL>` is a standalone column
            // header above the table, `<VAL>` printed unbound on the row).
            if !compact_conds.is_empty() {
                let compact_line = compact_condition(line);
                if compact_conds.iter().any(|compact| {
                    !compact_line.contains(compact.as_str())
                        && !condition_matches_header_column(
                            compact,
                            line,
                            page_lines,
                            layout.header_line,
                        )
                }) {
                    note_fail(5, "declared condition not printed on source line");
                    return WindowVerdict::Continue;
                }
            }
            // Check every word outside the matched value span:
            // - Outside `row.quote`: only `mpn`, declared condition tokens, or split bus tokens
            //   (`I\n2C` -> `I 2C`) may carry digits.
            // - Inside `row.quote`: also allow matched value numbers, condition tokens, `mpn`,
            //   bare numeric/percentage Min/Typ/Max table column siblings, footnote tokens, and
            //   inline `<SYM> = <NUM><UNIT>` test-condition fragments.
            let check_segment = |segment: &str, inside_quote: bool| -> bool {
                let words: Vec<&str> = segment.split_whitespace().collect();
                words.iter().enumerate().all(|(idx, &word)| {
                    if !word.chars().any(|c| c.is_ascii_digit()) {
                        return true;
                    }
                    if matches_mpn(word, mpn) {
                        return true;
                    }
                    if is_split_bus_token(&words, idx, &row.conditions) {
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
                        let clean_word = word.trim_matches(['(', ')', ':', ',', ';', '[', ']']);
                        if allowed_inline_variants.contains(&clean_word) {
                            return true;
                        }
                        if !word_nums.is_empty()
                            && word_nums
                                .iter()
                                .all(|n| value_numbers.iter().any(|v| v == n))
                        {
                            return true;
                        }
                        if is_bare_number_token(word) || is_paren_footnote_token(word) {
                            return true;
                        }
                        if is_inline_quote_condition_word(&words, idx, &row.conditions) {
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

            if check_segment(before_quote, false)
                && check_segment(after_quote, false)
                && check_segment(quote_before_val, true)
                && check_segment(quote_after_val, true)
            {
                return WindowVerdict::Pass;
            }
            note_fail(6, "unmatched numeric or variant token on line");
            WindowVerdict::BreakRun
        };

    let mut buf = WindowBuf {
        text: String::with_capacity(MAX_WINDOW_CHARS + 64),
        line_starts: Vec::with_capacity(MAX_WINDOW_LINES),
    };

    // Pass 1: intra-paragraph windows, pre-filtered by `para.joined.contains(&norm_quote)`.
    for para in &norm_page.paragraphs {
        if !para.joined.contains(&norm_quote) {
            continue;
        }
        let lines = &para.lines;
        for start in 0..lines.len() {
            let max_len = MAX_WINDOW_LINES.min(lines.len() - start);
            buf.text.clear();
            buf.line_starts.clear();
            for (offset, (line_idx, norm_line)) in lines[start..start + max_len].iter().enumerate()
            {
                let start_byte = if buf.text.is_empty() {
                    0
                } else {
                    buf.text.push(' ');
                    buf.text.len()
                };
                buf.line_starts.push((start_byte, *line_idx));
                buf.text.push_str(norm_line);
                if offset > 0 && buf.text.len() > MAX_WINDOW_CHARS {
                    break;
                }
                match eval_window(&buf, &mut best_rank, &mut best_reason) {
                    WindowVerdict::Pass => return Ok(()),
                    WindowVerdict::BreakRun => break,
                    WindowVerdict::Continue => {}
                }
            }
        }
    }

    // Pass 2: bounded fallback bridging at most 1 blank line between adjacent
    // paragraphs, only when Pass 1 never found `norm_quote` at all.
    if best_rank == 0 {
        for pair in norm_page.paragraphs.windows(2) {
            let para_a = &pair[0].lines;
            let para_b = &pair[1].lines;
            let (Some(&(last_a, _)), Some(&(first_b, _))) = (para_a.last(), para_b.first()) else {
                continue;
            };
            if first_b > last_a + 2 {
                continue;
            }
            let a_ends_with_digit = para_a
                .last()
                .and_then(|(_, line)| line.split_whitespace().last())
                .is_some_and(|w| w.chars().any(|c| c.is_ascii_digit()));
            let b_tokens: usize = para_b
                .iter()
                .map(|(_, l)| l.split_whitespace().count())
                .sum();
            if a_ends_with_digit || b_tokens < 2 {
                continue;
            }
            let split = para_a.len();
            let total_len = split + para_b.len();
            for start in 0..split {
                let max_len = MAX_WINDOW_LINES.min(total_len - start);
                if start + max_len <= split {
                    continue;
                }
                buf.text.clear();
                buf.line_starts.clear();
                for offset in 0..max_len {
                    let idx = start + offset;
                    let (line_idx, norm_line) = if idx < split {
                        (&para_a[idx].0, para_a[idx].1.as_str())
                    } else {
                        (&para_b[idx - split].0, para_b[idx - split].1.as_str())
                    };
                    let start_byte = if buf.text.is_empty() {
                        0
                    } else {
                        buf.text.push(' ');
                        buf.text.len()
                    };
                    buf.line_starts.push((start_byte, *line_idx));
                    buf.text.push_str(norm_line);
                    if offset > 0 && buf.text.len() > MAX_WINDOW_CHARS {
                        break;
                    }
                    if idx >= split {
                        match eval_window(&buf, &mut best_rank, &mut best_reason) {
                            WindowVerdict::Pass => return Ok(()),
                            WindowVerdict::BreakRun => break,
                            WindowVerdict::Continue => {}
                        }
                    }
                }
            }
        }
    }
    Err(best_reason)
}

/// Extract a printed supply-rail token (e.g. `VDD`, `VBB`, `VBAT`, `VDDA`,
/// `VDDIO`, `IOVDD`, `AVDD`, `DVDD`, `PVDD`, `VCC`, `VCCA`, `VCCB`, `VM`,
/// `VBUS`, `VS`) or per-pin vs total current scope phrase printed in `row.label`
/// or `row.quote`.
fn extract_rail_or_scope_qualifier(row: &Rating) -> Option<String> {
    const RAIL_NAMES: &[&str] = &[
        "vddio2", "vddio", "vddusb", "vddcore", "vdd_core", "vdda", "vddd", "vddp", "vddh", "vddl",
        "vddq", "vdds", "vdd1", "vdd2", "vdd", "vbat", "vbb", "vcca", "vccb", "vccio", "vcc1",
        "vcc2", "vcc", "avdd", "dvdd", "pvdd", "iovdd", "ovdd", "cvdd", "svdd", "lvdd", "hvdd",
        "vref+", "vref", "vmot", "vm", "vbus", "vreg_vin", "vin", "vs",
    ];
    for text in [row.label.as_str(), row.quote.as_str()] {
        for raw_tok in text.split(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '/')
        }) {
            let clean = raw_tok.trim();
            if clean.is_empty() {
                continue;
            }
            let lower = clean.to_ascii_lowercase();
            if RAIL_NAMES.contains(&lower.as_str()) {
                return Some(clean.to_string());
            }
        }
    }
    // Check per-pin vs total current scope phrases (returning the exact printed slice
    // so `cited` verifies it verbatim against the source line).
    const SCOPE_PHRASES: &[&str] = &[
        "per i/o pin",
        "per i/o",
        "per pin",
        "any i/o",
        "single i/o",
        "each i/o",
        "single pin",
        "each pin",
        "total current",
        "total vdd",
        "total vss",
        "all i/o",
        "sum of",
        "total",
    ];
    for text in [row.label.as_str(), row.quote.as_str()] {
        let lower = text.to_ascii_lowercase();
        for &phrase in SCOPE_PHRASES {
            if let Some(pos) = lower.find(phrase)
                && text.is_char_boundary(pos)
                && text.is_char_boundary(pos + phrase.len())
            {
                return Some(text[pos..pos + phrase.len()].trim().to_string());
            }
        }
    }
    None
}

/// Before flagging `ratings.conflict` on colliding `(field, meaning, condition_key)`,
/// disambiguate rows that carry distinct printed supply rails (`VDD`, `VBB`,
/// `VBAT`, `VDDA`, `VDDIO`), per-I/O-pin vs total current scopes, or distinct
/// non-empty printed `label`s by qualifying each row's `conditions` with its
/// printed rail/scope label. Genuine same-scope disagreements remain colliding.
fn disambiguate_scoped_ratings(rows: &mut [Rating]) {
    let mut visited = vec![false; rows.len()];
    for i in 0..rows.len() {
        if visited[i] {
            continue;
        }
        let key = (
            rows[i].field.clone(),
            rows[i].meaning.clone(),
            condition_key(&rows[i].conditions),
        );
        let mut group: Vec<usize> = vec![i];
        visited[i] = true;
        for j in (i + 1)..rows.len() {
            if !visited[j]
                && rows[j].field == key.0
                && rows[j].meaning == key.1
                && condition_key(&rows[j].conditions) == key.2
            {
                visited[j] = true;
                group.push(j);
            }
        }
        if group.len() < 2 {
            continue;
        }
        let first_val = compact_condition(&rows[group[0]].value);
        if group
            .iter()
            .all(|&idx| compact_condition(&rows[idx].value) == first_val)
        {
            continue;
        }
        // Try concise rail/scope discriminators first (when every row yields one
        // and at least 2 distinct discriminators exist in the group).
        let rail_quals: Vec<Option<String>> = group
            .iter()
            .map(|&idx| extract_rail_or_scope_qualifier(&rows[idx]))
            .collect();
        let chosen: Option<Vec<String>> = if rail_quals.iter().all(Option::is_some) {
            let unpacked: Vec<String> = rail_quals.into_iter().flatten().collect();
            let first_q = compact_condition(&unpacked[0]);
            if unpacked.iter().any(|q| compact_condition(q) != first_q) {
                Some(unpacked)
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            // Fall back to distinct non-empty printed `row.label`s.
            let labels: Vec<String> = group
                .iter()
                .map(|&idx| rows[idx].label.trim().to_string())
                .collect();
            if labels.iter().all(|l| !l.is_empty()) {
                let first_l = compact_condition(&labels[0]);
                if labels.iter().any(|l| compact_condition(l) != first_l) {
                    return Some(labels);
                }
            }
            None
        });
        if let Some(qualifiers) = chosen {
            for (&idx, qual) in group.iter().zip(qualifiers) {
                let q_key = compact_condition(&qual);
                if !q_key.is_empty()
                    && rows[idx].conditions.len() < 8
                    && !condition_key(&rows[idx].conditions).contains(&q_key)
                {
                    rows[idx].conditions.push(qual);
                }
            }
        }
    }
}

fn finish_ratings_check(state: &mut State) -> Vec<Request> {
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

pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
) -> Vec<Request> {
    if what == "ratings-check" {
        if !state.ratings.probing {
            match refusal {
                None => return finish_ratings_check(state),
                Some(refusal) if state.ratings.rows.len() <= 1 => {
                    return omit(state, &refusal.message);
                }
                Some(_) => {
                    // Batch dry_run refused with >1 rating: isolate failing
                    // rating(s) by probing one by one so valid ratings survive.
                    let mut all = core::mem::take(&mut state.ratings.rows);
                    let first = all.remove(0);
                    state.ratings.probing = true;
                    state.ratings.probe_queue = all;
                    state.ratings.probe_kept.clear();
                    state.ratings.probe_rejected.clear();
                    state.ratings.rows = vec![first];
                    return ask(state, "ratings-check", Phase::PartDraft);
                }
            }
        }
        if let Some(cur) = state.ratings.rows.pop() {
            match refusal {
                None => state.ratings.probe_kept.push(cur),
                Some(refusal) => state.ratings.probe_rejected.push(format!(
                    "{} ({}): {}",
                    cur.field, cur.value, refusal.message
                )),
            }
        }
        if !state.ratings.probe_queue.is_empty() {
            let next = state.ratings.probe_queue.remove(0);
            state.ratings.rows = vec![next];
            return ask(state, "ratings-check", Phase::PartDraft);
        }
        state.ratings.probing = false;
        let kept = core::mem::take(&mut state.ratings.probe_kept);
        let rejected = core::mem::take(&mut state.ratings.probe_rejected);
        if kept.is_empty() {
            let why = if rejected.is_empty() {
                "All ratings were refused by the engine.".to_string()
            } else {
                format!(
                    "All ratings were refused by the engine: {}.",
                    rejected.join("; ")
                )
            };
            return omit(state, &why);
        }
        state.ratings.rows = kept;
        if !rejected.is_empty() {
            flag_ratings_incomplete(
                state,
                format!(
                    "Engine refused {} rating(s): {}.",
                    rejected.len(),
                    rejected.join("; ")
                ),
            );
        }
        return finish_ratings_check(state);
    }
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
            let mut rows = core::mem::take(&mut state.ratings.rows);
            state.ratings.text.clear();
            disambiguate_scoped_ratings(&mut rows);
            let mut conflict_keys: Vec<(String, String, Vec<String>)> = Vec::new();
            for row in &rows {
                let key = (
                    row.field.clone(),
                    row.meaning.clone(),
                    condition_key(&row.conditions),
                );
                let row_val = compact_condition(&row.value);
                let has_conflict = rows.iter().any(|other| {
                    other.field == key.0
                        && other.meaning == key.1
                        && condition_key(&other.conditions) == key.2
                        && compact_condition(&other.value) != row_val
                });
                if has_conflict && !conflict_keys.iter().any(|k| k == &key) {
                    conflict_keys.push(key);
                }
            }
            for (field, meaning, conds) in &conflict_keys {
                let mut vals: Vec<&str> = Vec::new();
                for r in &rows {
                    if r.field == *field
                        && r.meaning == *meaning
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
                        "Conflicting {meaning} ratings for {field}{scope}: {}.",
                        vals.join(" vs ")
                    )),
                );
            }
            let mut kept_keys: Vec<(String, String, Vec<String>)> = Vec::new();
            let mut dropped_reasons: Vec<String> = Vec::new();
            let mut normalized_pages: BTreeMap<u32, NormalizedPage<'_>> = BTreeMap::new();
            let mut layout_cache: BTreeMap<(u32, usize), ColumnLayout> = BTreeMap::new();
            for row in &rows {
                let key = (
                    row.field.clone(),
                    row.meaning.clone(),
                    condition_key(&row.conditions),
                );
                if conflict_keys.iter().any(|k| k == &key) {
                    dropped_reasons.push(format!(
                        "{} ({}): conflicting rating for same conditions",
                        row.field, row.value
                    ));
                    continue;
                }
                if kept_keys.iter().any(|k| k == &key) {
                    continue;
                }
                if !state.pages.ratings.contains(&row.page) {
                    dropped_reasons.push(format!(
                        "{} ({}): page {} not in cited ratings pages",
                        row.field, row.value, row.page
                    ));
                    continue;
                }
                match pages.get(&row.page) {
                    Some(p) => {
                        let norm_page = normalized_pages
                            .entry(row.page)
                            .or_insert_with(|| NormalizedPage::new(p));
                        match cite_check_normalized(
                            row,
                            row.page,
                            norm_page,
                            &state.mpn,
                            &mut layout_cache,
                        ) {
                            Ok(()) => {
                                kept_keys.push(key);
                                state.ratings.rows.push(row.clone());
                            }
                            Err(reason) => {
                                dropped_reasons
                                    .push(format!("{} ({}): {reason}", row.field, row.value));
                            }
                        }
                    }
                    None => {
                        dropped_reasons.push(format!(
                            "{} ({}): page {} text missing",
                            row.field, row.value, row.page
                        ));
                    }
                }
            }
            if state.ratings.rows.is_empty() {
                let prefix = if conflict_keys.is_empty() {
                    "No unique rating passed the printed evidence check"
                } else {
                    "Conflicting ratings for the same operating conditions were omitted"
                };
                let why = if dropped_reasons.is_empty() {
                    format!("{prefix}.")
                } else {
                    format!("{prefix}: {}.", dropped_reasons.join("; "))
                };
                return omit(state, &why);
            }
            if !dropped_reasons.is_empty() {
                flag_ratings_incomplete(
                    state,
                    format!(
                        "Omitted {} rating(s): {}.",
                        dropped_reasons.len(),
                        dropped_reasons.join("; ")
                    ),
                );
            }
            ask(state, "ratings-check", Phase::PartDraft)
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(field: &str, meaning: &str, value: &str, label: &str, page: u32, quote: &str) -> Rating {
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
        assert!(
            params.contains("133 MHz") && params.contains("104 MHz"),
            "{params}"
        );
        assert!(
            !state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.omitted"
                    || n.code == "ratings.incomplete"
                    || n.code == "ratings.conflict"),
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
            state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.conflict"),
            "expected ratings.conflict flag: {:?}",
            state.review_notes
        );
        assert!(
            state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.omitted"),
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

    #[test]
    fn en_dash_negative_signs_and_multi_variant_columns_enforced() {
        // Standalone row with Unicode en-dash (`–`) negative signs.
        let temp_plain = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 85 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature –55 125 –40 85 °C",
        );
        assert!(cited(
            &temp_plain,
            "TA Operating free-air temperature –55 125 –40 85 °C",
            "SN74HC595DR"
        ));
        // Figure-dash (`‒`) unary minus also normalizes cleanly while preserving range dashes.
        assert_eq!(normalize_evidence("‒40–85 °C"), "-40–85 °C");
        assert_eq!(normalize_evidence("3.0–3.6 V"), "3.0–3.6 V");

        // Missing minus sign must still be rejected.
        let unsigned_temp = row(
            "Operating temperature",
            "minimum_rating",
            "40 to 85 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature –55 125 –40 85 °C",
        );
        assert!(!cited(
            &unsigned_temp,
            "TA Operating free-air temperature –55 125 –40 85 °C",
            "SN74HC595DR"
        ));

        // Full multi-variant table with ordered SN54HC595 (col 0) and SN74HC595 (col 1) columns.
        let page = "\
6.3 Recommended Operating Conditions

over operating free-air temperature range (unless otherwise noted) (1)

SN54HC595 SN74HC595
UNIT
MIN NOM MAX MIN NOM MAX

VCC Supply voltage 2 5 6 2 5 6 V

TA Operating free-air temperature –55 125 –40 85 °C";

        let sn74_temp = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to +85 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature –55 125 –40 85 °C",
        );
        assert!(cited(&sn74_temp, page, "SN74HC595DR"));

        // SN54 column (-55 to +125) and mixed columns (-55 to +85) must be rejected for SN74HC595DR.
        let sn54_temp = row(
            "Operating temperature",
            "minimum_rating",
            "-55 to +125 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature –55 125 –40 85 °C",
        );
        assert!(!cited(&sn54_temp, page, "SN74HC595DR"));
        assert!(cited(&sn54_temp, page, "SN54HC595J"));
        assert!(!cited(&sn74_temp, page, "SN54HC595J"));

        let mixed_temp = row(
            "Operating temperature",
            "minimum_rating",
            "-55 to +85 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature –55 125 –40 85 °C",
        );
        assert!(!cited(&mixed_temp, page, "SN74HC595DR"));

        // Supply voltage outer bounds [2, 6] pass; interior NOM used as MAX [2, 5] is rejected!
        let vcc_ok = row(
            "Supply voltage",
            "minimum_rating",
            "2–6 V",
            "Supply voltage",
            4,
            "VCC Supply voltage 2 5 6 2 5 6 V",
        );
        assert!(cited(&vcc_ok, page, "SN74HC595DR"));

        let vcc_wrong_upper = row(
            "Supply voltage",
            "minimum_rating",
            "2–5 V",
            "Supply voltage",
            4,
            "VCC Supply voltage 2 5 6 2 5 6 V",
        );
        assert!(!cited(&vcc_wrong_upper, page, "SN74HC595DR"));

        // Single-column-group MIN NOM MAX also rejects NOM used as MIN or MAX.
        let single_row = "MIN NOM MAX UNIT\nVCC Supply voltage 2 5 6 V";
        let single_ok = row(
            "Supply voltage",
            "minimum_rating",
            "2–6 V",
            "Supply voltage",
            4,
            "VCC Supply voltage 2 5 6 V",
        );
        let single_wrong_upper = row(
            "Supply voltage",
            "minimum_rating",
            "2–5 V",
            "Supply voltage",
            4,
            "VCC Supply voltage 2 5 6 V",
        );
        let single_wrong_lower = row(
            "Supply voltage",
            "minimum_rating",
            "5–6 V",
            "Supply voltage",
            4,
            "VCC Supply voltage 2 5 6 V",
        );
        assert!(cited(&single_ok, single_row, "EXR-6"));
        assert!(!cited(&single_wrong_upper, single_row, "EXR-6"));
        assert!(!cited(&single_wrong_lower, single_row, "EXR-6"));
    }

    #[test]
    fn stacked_single_paragraph_table_row_matches_without_cross_variant_bleed() {
        let page = "\
AMS1117-2.85 VIN = 4.35V 2.808
2.7645
2.850
2.850
2.892
2.9355
V
V
AMS1117-3.3 VIN = 4.8V 3.251
3.201
3.300
3.300
3.349
3.399
V
V
AMS1117-5.0 VIN = 6.5V 4.925
4.850
5.000
5.000
5.075
5.150
V
V";

        let mut vout_33 = row(
            "Output voltage",
            "exact_nominal",
            "3.300 V",
            "AMS1117-3.3",
            2,
            "AMS1117-3.3 VIN = 4.8V 3.251 3.201 3.300 3.300 3.349 3.399 V V",
        );
        vout_33.conditions = vec!["VIN = 4.8V".into()];
        assert!(cited(&vout_33, page, "AMS1117-3.3"));

        // Sibling variant AMS1117-5.0 value must NEVER pass for AMS1117-3.3.
        let mut vout_50 = row(
            "Output voltage",
            "exact_nominal",
            "5.000 V",
            "AMS1117-5.0",
            2,
            "AMS1117-5.0 VIN = 6.5V 4.925 4.850 5.000 5.000 5.075 5.150 V V",
        );
        vout_50.conditions = vec!["VIN = 6.5V".into()];
        assert!(!cited(&vout_50, page, "AMS1117-3.3"));
        assert!(cited(&vout_50, page, "AMS1117-5.0"));
    }

    #[test]
    fn slash_separated_typicals_allowed_only_strictly_inside_continuous_range() {
        let page = "\
Power Supply Supplies Min Typ Max Units
IOVDD a Digital IO 1.62 1.8 / 3.3 3.63 V
VREG_VIN Voltage regulator 1.62 1.8 / 3.3 3.63 V";

        let mut iovdd = row(
            "Supply voltage",
            "minimum_rating",
            "1.62–3.63 V",
            "IOVDD",
            599,
            "IOVDD a Digital IO 1.62 1.8 / 3.3 3.63 V",
        );
        iovdd.conditions = vec!["IOVDD".into()];
        assert!(cited(&iovdd, page, "SC0914(7)"));

        let mut vreg_vin = row(
            "Supply voltage",
            "minimum_rating",
            "1.62–3.63 V",
            "VREG_VIN",
            599,
            "VREG_VIN Voltage regulator 1.62 1.8 / 3.3 3.63 V",
        );
        vreg_vin.conditions = vec!["VREG_VIN".into()];
        assert!(cited(&vreg_vin, page, "SC0914(7)"));

        // Claiming the interior slashed typicals `1.8–3.3 V` as a range must be REJECTED.
        let mut false_inner_range = iovdd.clone();
        false_inner_range.value = "1.8–3.3 V".into();
        assert!(!cited(&false_inner_range, page, "SC0914(7)"));

        // Claiming a range whose endpoint touches a slashed value must be REJECTED.
        let slashed_endpoint = row(
            "Supply voltage",
            "minimum_rating",
            "1.8–3.63 V",
            "VCC",
            5,
            "VCC 1.8 / 3.3 3.63 V",
        );
        assert!(!cited(&slashed_endpoint, "VCC 1.8 / 3.3 3.63 V", "EXR-6"));

        // Single nominal value on a slash-separated alternative row must remain REJECTED.
        let nominal_slash = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "VCC",
            5,
            "VCC 3.3 / 5.0 V",
        );
        assert!(!cited(&nominal_slash, "VCC 3.3 / 5.0 V", "EXR-6"));
    }

    #[test]
    fn nominal_and_limit_columns_enforced_on_min_typ_max_rows() {
        // Stacked column-major Min / Typ / Max table (AMS1117 p2 style):
        // Min=[3.251, 3.201], Typ=[3.300, 3.300], Max=[3.349, 3.399].
        let ams_page = "\
ELECTRICAL CHARACTERISTICS
Parameter
Device Conditions Min  Typ  Max Units

Output Voltage
AMS1117-3.3 VIN = 4.8V 3.251
3.201
3.300
3.300
3.349
3.399
V
V";
        let quote = "AMS1117-3.3 VIN = 4.8V 3.251 3.201 3.300 3.300 3.349 3.399 V V";
        let make_ams = |val: &str, meaning: &str, kind: &str| {
            let mut r = row("Output voltage", meaning, val, "AMS1117-3.3", 2, quote);
            r.kind = kind.into();
            r.conditions = vec!["VIN = 4.8V".into()];
            r
        };
        assert!(cited(
            &make_ams("3.300 V", "exact_nominal", "nominal"),
            ams_page,
            "AMS1117-3.3"
        ));
        assert!(cited(
            &make_ams("3.300 V", "typical", "typical"),
            ams_page,
            "AMS1117-3.3"
        ));
        for wrong in ["3.251 V", "3.201 V", "3.349 V", "3.399 V"] {
            assert!(
                !cited(
                    &make_ams(wrong, "exact_nominal", "nominal"),
                    ams_page,
                    "AMS1117-3.3"
                ),
                "must reject {wrong} as exact_nominal"
            );
            assert!(
                !cited(
                    &make_ams(wrong, "typical", "typical"),
                    ams_page,
                    "AMS1117-3.3"
                ),
                "must reject {wrong} as typical"
            );
        }

        // Standard single-row Min / Typ / Max rejects Min and Max as nominal.
        let single_row_page = "Parameter Conditions Min Typ Max Units\nOutput Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V";
        for (val, expected) in [("3.3 V", true), ("3.234 V", false), ("3.366 V", false)] {
            let mut r = row(
                "Output voltage",
                "exact_nominal",
                val,
                "Output Voltage",
                8,
                "Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V",
            );
            r.conditions = vec!["VIN = 4.3 V".into(), "IOUT = 10 mA".into()];
            assert_eq!(
                cited(&r, single_row_page, "AP2112K-3.3TRG1"),
                expected,
                "single-row Min/Typ/Max value {val}"
            );
        }

        // Row-major repeated subrows: [min0, typ0, max0, min1, typ1, max1].
        let row_major_page = "Min Typ Max Units\nAMS1117-3.3 3.251 3.300 3.349 3.201 3.300 3.399 V";
        let rm_quote = "AMS1117-3.3 3.251 3.300 3.349 3.201 3.300 3.399 V";
        assert!(cited(
            &row(
                "Output voltage",
                "exact_nominal",
                "3.300 V",
                "AMS1117-3.3",
                2,
                rm_quote
            ),
            row_major_page,
            "AMS1117-3.3"
        ));
        for wrong in ["3.251 V", "3.201 V", "3.349 V", "3.399 V"] {
            assert!(
                !cited(
                    &row(
                        "Output voltage",
                        "exact_nominal",
                        wrong,
                        "AMS1117-3.3",
                        2,
                        rm_quote
                    ),
                    row_major_page,
                    "AMS1117-3.3"
                ),
                "row-major must reject {wrong}"
            );
        }

        // Minimum rating & maximum limit column alignment on 3-column Min / Typ / Max rows.
        let limit_page = "Parameter Min Typ Max Units\nCurrent limit 900 1100 1500 mA\nDropout voltage 0.8 1.1 1.3 V";
        let mut clim = row(
            "Current limit",
            "minimum_rating",
            "900 mA",
            "Current limit",
            3,
            "Current limit 900 1100 1500 mA",
        );
        clim.kind = "limit".into();
        assert!(cited(&clim, limit_page, "EXR-6"));
        clim.value = "1100 mA".into();
        assert!(!cited(&clim, limit_page, "EXR-6"));
        clim.value = "1500 mA".into();
        assert!(!cited(&clim, limit_page, "EXR-6"));

        let mut vdrop = row(
            "Dropout voltage",
            "maximum_limit",
            "1.3 V",
            "Dropout voltage",
            3,
            "Dropout voltage 0.8 1.1 1.3 V",
        );
        vdrop.kind = "limit".into();
        assert!(cited(&vdrop, limit_page, "EXR-6"));
        vdrop.value = "1.1 V".into();
        assert!(!cited(&vdrop, limit_page, "EXR-6"));
        vdrop.value = "0.8 V".into();
        assert!(!cited(&vdrop, limit_page, "EXR-6"));

        // 2-value Typ/Max row under a Min/Typ/Max header still allows Typ=1.1 V and Max=1.3 V.
        let typ_max_page = "Parameter Min Typ Max Units\nDropout voltage 1.1 1.3 V";
        let mut drop_typ = row(
            "Dropout voltage",
            "typical",
            "1.1 V",
            "Dropout voltage",
            3,
            "Dropout voltage 1.1 1.3 V",
        );
        drop_typ.kind = "typical".into();
        assert!(cited(&drop_typ, typ_max_page, "EXR-6"));
        let mut drop_max = row(
            "Dropout voltage",
            "maximum_limit",
            "1.3 V",
            "Dropout voltage",
            3,
            "Dropout voltage 1.1 1.3 V",
        );
        drop_max.kind = "limit".into();
        assert!(cited(&drop_max, typ_max_page, "EXR-6"));

        // 2-column Min/Max table with NO Typ/Nom column rejects Min and Max as exact_nominal.
        let min_max_only = "Parameter Min Max Units\nOutput Voltage 3.251 3.349 V";
        for wrong in ["3.251 V", "3.349 V"] {
            assert!(
                !cited(
                    &row(
                        "Output voltage",
                        "exact_nominal",
                        wrong,
                        "Output Voltage",
                        2,
                        "Output Voltage 3.251 3.349 V"
                    ),
                    min_max_only,
                    "EXR-6"
                ),
                "Min/Max-only table must reject {wrong} as exact_nominal"
            );
        }

        // Blank Typ placeholder dash ("—") rejects Min and Max as exact_nominal.
        let blank_typ = "Parameter Min Typ Max Units\nOutput Voltage 3.251 — 3.349 V";
        for wrong in ["3.251 V", "3.349 V"] {
            assert!(
                !cited(
                    &row(
                        "Output voltage",
                        "exact_nominal",
                        wrong,
                        "Output Voltage",
                        2,
                        "Output Voltage 3.251 — 3.349 V"
                    ),
                    blank_typ,
                    "EXR-6"
                ),
                "blank-Typ placeholder must reject {wrong} as exact_nominal"
            );
        }

        // Multi-variant single-value column alignment.
        let mv_page = "\
SN54HC595 SN74HC595
MIN NOM MAX MIN NOM MAX UNIT
Output Voltage 2.5 3.3 3.6 4.5 5.0 5.5 V";
        assert!(cited(
            &row(
                "Output voltage",
                "exact_nominal",
                "5.0 V",
                "Output Voltage",
                4,
                "Output Voltage 2.5 3.3 3.6 4.5 5.0 5.5 V"
            ),
            mv_page,
            "SN74HC595DR"
        ));
        for wrong in ["3.3 V", "4.5 V", "5.5 V", "2.5 V"] {
            assert!(
                !cited(
                    &row(
                        "Output voltage",
                        "exact_nominal",
                        wrong,
                        "Output Voltage",
                        4,
                        "Output Voltage 2.5 3.3 3.6 4.5 5.0 5.5 V"
                    ),
                    mv_page,
                    "SN74HC595DR"
                ),
                "multi-variant must reject {wrong} for SN74HC595DR"
            );
        }

        // Condition values (e.g. VIN = 4.8V / VIN = 4.3V / 1mA ≤ IOUT ≤ 30mA) must NEVER
        // be accepted as the rating value without independent printed column evidence.
        for wrong_vin in ["4.8V", "4.8 V"] {
            assert!(
                !cited(
                    &make_ams(wrong_vin, "exact_nominal", "nominal"),
                    ams_page,
                    "AMS1117-3.3"
                ),
                "AMS1117 VIN condition {wrong_vin} must be rejected as nominal Output voltage"
            );
        }

        let ap_page = "Parameter Conditions Min Typ Max Units\nVOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT\n*98.5% 3.3 VOUT\n*101.5% V";
        let ap_quote =
            "VOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT *98.5% 3.3 VOUT *101.5% V";
        let mut ap_ok = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output Voltage",
            8,
            ap_quote,
        );
        ap_ok.kind = "nominal".into();
        ap_ok.conditions = vec!["VIN = 4.3V".into(), "1mA ≤ IOUT ≤ 30mA".into()];
        assert!(cited(&ap_ok, ap_page, "AP2112K-3.3TRG1"));
        for wrong_vin in ["4.3V", "4.3 V"] {
            let mut ap_bad = ap_ok.clone();
            ap_bad.value = wrong_vin.into();
            assert!(
                !cited(&ap_bad, ap_page, "AP2112K-3.3TRG1"),
                "AP2112 VIN condition {wrong_vin} must be rejected as nominal Output voltage"
            );
        }
        // Condition inequality bounds (1mA / 30mA in `1mA ≤ IOUT ≤ 30mA`) must also be rejected.
        for wrong_cond in ["1mA", "30mA"] {
            let mut bad_i = row(
                "Output current",
                "minimum_rating",
                wrong_cond,
                "Output Voltage",
                8,
                ap_quote,
            );
            bad_i.kind = "capability".into();
            bad_i.conditions = vec!["VIN = 4.3V".into(), "1mA ≤ IOUT ≤ 30mA".into()];
            assert!(
                !cited(&bad_i, ap_page, "AP2112K-3.3TRG1"),
                "condition inequality bound {wrong_cond} must be rejected"
            );
        }
        // Independent column evidence passes even when the same number also appears in a condition,
        // while a condition-only quote with no independent column evidence is rejected.
        let mut same_num_indep = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output Voltage",
            8,
            "Output Voltage VIN = 3.3V 3.234 3.3 3.366 V",
        );
        same_num_indep.conditions = vec!["VIN = 3.3V".into()];
        assert!(cited(
            &same_num_indep,
            "Min Typ Max Units\nOutput Voltage VIN = 3.3V 3.234 3.3 3.366 V",
            "EXR-6"
        ));
        let mut cond_only = row(
            "Output voltage",
            "exact_nominal",
            "3.3V",
            "Output Voltage",
            8,
            "Output Voltage VIN = 3.3V",
        );
        cond_only.conditions = vec!["VIN = 3.3V".into()];
        assert!(!cited(&cond_only, "Output Voltage VIN = 3.3V", "EXR-6"));

        // Exact Winbond W25Q128JV p61 rows: case-sensitive `FR` vs `fR` symbols and
        // `3.0 3.6 V` voltage column must not block `FR = 133MHz` / `FR = 104MHz`,
        // while stealing `fR = 50MHz` under `label = "FR"` stays rejected.
        let winbond_p61 = "\
9.2 Operating Ranges
PARAMETER SYMBOL CONDITIONS MIN MAX UNIT
FR = 133MHz, fR = 50MHz 3.0 3.6 V
Supply Voltage(1) VCC
FR = 104MHz, fR = 50MHz 2.7 3.0 V";
        let mut wb_133 = row(
            "Frequency",
            "maximum_limit",
            "133MHz",
            "FR",
            61,
            "FR = 133MHz,  fR = 50MHz 3.0 3.6 V",
        );
        wb_133.kind = "limit".into();
        wb_133.conditions = vec!["3.0 3.6 V".into(), "fR = 50MHz".into()];
        assert!(cited(&wb_133, winbond_p61, "W25Q128JVSIQ"));

        let mut wb_104 = row(
            "Frequency",
            "maximum_limit",
            "104MHz",
            "FR",
            61,
            "FR = 104MHz,  fR = 50MHz 2.7 3.0 V",
        );
        wb_104.kind = "limit".into();
        wb_104.conditions = vec!["2.7 3.0 V".into(), "fR = 50MHz".into()];
        assert!(cited(&wb_104, winbond_p61, "W25Q128JVSIQ"));

        // Stealing `fR = 50MHz` as `FR` must be rejected.
        let mut wb_wrong_fr = wb_133.clone();
        wb_wrong_fr.value = "50MHz".into();
        assert!(!cited(&wb_wrong_fr, winbond_p61, "W25Q128JVSIQ"));

        // Exact ESP32-S3-WROOM-1 p2 range with tilde separator (`3.0 ~ 3.6 V`)
        // plus `..` and `…` separators aligned with `split_range_text`.
        for sep in ["~", "..", "…", "to", "TO"] {
            let line = format!("Operating voltage/Power supply: 3.0 {sep} 3.6 V");
            let mut esp_vcc = row(
                "Supply voltage",
                "minimum_rating",
                "3.0–3.6 V",
                "Operating voltage/Power supply",
                2,
                &line,
            );
            esp_vcc.kind = "operating_range".into();
            assert!(
                cited(&esp_vcc, &line, "ESP32-S3-WROOM-1-N16R8"),
                "expected separator `{sep}` to pass for `{line}`"
            );
        }

        // Adjacent temperature grade/version bullets without direct MPN evidence
        // (ESP32-S3-WROOM-1 p2) must be rejected so N16R8 cannot save the H4 105 °C grade,
        // while the MPN-specific row in Table 1-1 passes and Supply voltage stays accepted.
        let esp_p2 = "\
Operating Conditions
• Operating voltage/Power supply: 3.0 ~ 3.6 V
• Operating ambient temperature:
– 65 °C version: –40 ~ 65 °C
– 85 °C version: –40 ~ 85 °C
– 105 °C version: –40 ~ 105 °C";
        let mut esp_p2_vcc = row(
            "Supply voltage",
            "minimum_rating",
            "3.0–3.6 V",
            "Operating voltage/Power supply",
            2,
            "Operating voltage/Power supply: 3.0 ~ 3.6 V",
        );
        esp_p2_vcc.kind = "operating_range".into();
        assert!(cited(&esp_p2_vcc, esp_p2, "ESP32-S3-WROOM-1-N16R8"));

        for (label, quote, val) in [
            (
                "105 °C version",
                "105 °C version: –40 ~ 105 °C",
                "-40 to 105 °C",
            ),
            (
                "85 °C version",
                "85 °C version: –40 ~ 85 °C",
                "-40 to 85 °C",
            ),
            (
                "65 °C version",
                "65 °C version: –40 ~ 65 °C",
                "-40 to 65 °C",
            ),
        ] {
            let mut grade = row(
                "Operating temperature",
                "minimum_rating",
                val,
                label,
                2,
                quote,
            );
            grade.kind = "operating_range".into();
            assert!(
                !cited(&grade, esp_p2, "ESP32-S3-WROOM-1-N16R8"),
                "unqualified grade `{quote}` must be rejected without MPN match"
            );
            grade.conditions = vec![label.into()];
            assert!(
                !cited(&grade, esp_p2, "ESP32-S3-WROOM-1-N16R8"),
                "unqualified grade `{quote}` must stay rejected even if copied into conditions"
            );
        }

        // Direct MPN-qualified row in Table 1-1 passes for N16R8 and rejects H4.
        let esp_t1 = "\
ESP32-S3-WROOM-1-H4 –40 ~ 105 °C
ESP32-S3-WROOM-1-N16R8 –40 ~ 65 °C";
        let mut n16r8_temp = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 65 °C",
            "ESP32-S3-WROOM-1-N16R8",
            3,
            "ESP32-S3-WROOM-1-N16R8 –40 ~ 65 °C",
        );
        n16r8_temp.kind = "operating_range".into();
        assert!(cited(&n16r8_temp, esp_t1, "ESP32-S3-WROOM-1-N16R8"));
        let mut h4_temp = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 105 °C",
            "ESP32-S3-WROOM-1-H4",
            3,
            "ESP32-S3-WROOM-1-H4 –40 ~ 105 °C",
        );
        h4_temp.kind = "operating_range".into();
        assert!(!cited(&h4_temp, esp_t1, "ESP32-S3-WROOM-1-N16R8"));

        // Winbond p61 Industrial / Industrial Plus without MPN match are also rejected.
        let wb_temp_page = "\
Ambient Temperature, Industrial –40 +85 °C
Operating Industrial Plus –40 +105 °C";
        let mut wb_ind_plus = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to +105 °C",
            "Industrial Plus",
            61,
            "Industrial Plus –40 +105 °C",
        );
        wb_ind_plus.kind = "operating_range".into();
        assert!(!cited(&wb_ind_plus, wb_temp_page, "W25Q128JVSIQ"));
    }

    #[test]
    fn multiline_pdf_quotes_normalize_to_single_line_for_draft_part_persistence()
    -> Result<(), String> {
        use crate::{Event, step};
        let mut state = crate::tests::started("AP2112K-3.3TRG1")?;
        state.open.clear();
        state.pages.document = "AP2112.pdf".into();
        state.pages.ratings = vec![1, 8];
        state.mpn = "AP2112K-3.3TRG1".into();
        state.manufacturer = "Diodes Incorporated".into();
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc_ap".into(),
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
                    r#"{"ratings":[{"field":"Rated current","meaning":"minimum_rating","kind":"capability","page":1,"location":"Features","label":"Output Current","value":"600mA","conditions":[],"quote":"Output Current: 600mA (Min.)"},{"field":"Output voltage","meaning":"exact_nominal","kind":"nominal","page":8,"location":"AP2112-3.3\nTable","label":"Output\nVoltage","value":"3.3 V","conditions":["VIN = 4.3V","1mA ≤ IOUT\n≤ 30mA"],"quote":"VOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT\n*98.5% 3.3 VOUT\n*101.5% V"}]}"#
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
                r#"{"/text":"=== page 1 ===\nOutput Current: 600mA (Min.)\n=== page 8 ===\nParameter Conditions Min Typ Max Units\nVOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT\n*98.5% 3.3 VOUT\n*101.5% V"}"#,
            ),
        )?;
        let [
            Request::Call {
                entry,
                params,
                dry_run: true,
                ..
            },
        ] = reqs.as_slice()
        else {
            return Err(format!("expected dry_run draft_part, got {reqs:?}"));
        };
        assert_eq!(entry, "library.draft_part");
        assert!(
            params.contains("600mA") && params.contains("3.3 V"),
            "{params}"
        );
        assert!(
            !params.contains("\\n") && !params.contains("\\r") && !params.contains("\\t"),
            "draft_part params must contain zero control escapes: {params}"
        );
        assert!(
            params.contains(
                "VOUT Output Voltage VIN = 4.3V, 1mA ≤ IOUT ≤ 30mA VOUT *98.5% 3.3 VOUT *101.5% V"
            ),
            "{params}"
        );
        assert!(
            !state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.omitted" || n.code == "ratings.incomplete"),
            "{:?}",
            state.review_notes
        );
        Ok(())
    }

    #[test]
    fn typical_and_max_same_field_ratings_coexist_while_same_meaning_conflicts_still_flag()
    -> Result<(), String> {
        use crate::{Event, step};
        let reply = |id, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc_ina".into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        // 1. Typical (330 µA) + Maximum (420 µA) Quiescent current under identical conditions
        //    must BOTH be preserved with zero ratings.conflict, and description + package_code
        //    must flow cleanly into library.draft_part.
        let mut state = crate::tests::started("Texas Instruments INA226AIDGSR")?;
        state.pages.document = "ina226.pdf".into();
        state.pages.ratings = vec![6];
        state.manufacturer = "Texas Instruments".into();
        state.mpn = "INA226AIDGSR".into();
        state.code = "VSSOP (DGS)".into();
        state.root_id = 25;
        state.open.clear();

        let reqs = start(&mut state);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err(format!("expected ratings-read, got {reqs:?}"));
        };
        let (state, reqs) = step(Some(state), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err(format!("expected ratings-model, got {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"description":"36-V, 16-bit, ultra-precise I2C output current/voltage/power monitor with alert","ratings":[{"field":"Quiescent current","meaning":"typical","kind":"typical","page":6,"location":"5.5","label":"Quiescent current","value":"330 µA","conditions":["TA = 25 °C","VS = 3.3 V"],"quote":"Quiescent current TA = 25 °C, VS = 3.3 V 330 420 µA"},{"field":"Quiescent current","meaning":"maximum_limit","kind":"limit","page":6,"location":"5.5","label":"Quiescent current","value":"420 µA","conditions":["TA = 25 °C","VS = 3.3 V"],"quote":"Quiescent current TA = 25 °C, VS = 3.3 V 330 420 µA"}]}"#.into(),
                ],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err(format!("expected ratings-cite, got {reqs:?}"));
        };
        let (state, reqs) = step(
            Some(state),
            reply(
                *id,
                r#"{"/text":"=== page 6 ===\nParameter Test Conditions Min Typ Max Unit\nIQ Quiescent current TA = 25 °C, VS = 3.3 V 330 420 µA"}"#,
            ),
        )?;
        let [
            Request::Call {
                entry,
                params,
                dry_run: true,
                ..
            },
        ] = reqs.as_slice()
        else {
            return Err(format!("expected dry_run draft_part, got {reqs:?}"));
        };
        assert_eq!(entry, "library.draft_part");
        assert!(
            params.contains("330 µA") && params.contains("420 µA"),
            "{params}"
        );
        assert!(params.contains(r#""meaning":"typical""#), "{params}");
        assert!(params.contains(r#""meaning":"maximum_limit""#), "{params}");
        assert!(
            params.contains(r#""package_code":"VSSOP (DGS)""#),
            "expected package_code in draft_part params: {params}"
        );
        assert!(
            params.contains(r#""description":"36-V, 16-bit, ultra-precise I2C output current/voltage/power monitor with alert""#),
            "expected description in draft_part params: {params}"
        );
        assert!(
            !state
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.conflict"),
            "distinct meanings must not trigger ratings.conflict: {:?}",
            state.review_notes
        );

        // 2. Negative control: two conflicting maximum_limit values for the same field
        //    and operating conditions MUST still trigger ratings.conflict!
        let mut st_bad = crate::tests::started("Texas Instruments INA226AIDGSR")?;
        st_bad.pages.document = "ina226.pdf".into();
        st_bad.pages.ratings = vec![6];
        st_bad.manufacturer = "Texas Instruments".into();
        st_bad.mpn = "INA226AIDGSR".into();
        st_bad.root_id = 25;
        st_bad.open.clear();

        let reqs = start(&mut st_bad);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-read".into());
        };
        let (st_bad, reqs) = step(Some(st_bad), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-model".into());
        };
        let (st_bad, reqs) = step(
            Some(st_bad),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"ratings":[{"field":"Quiescent current","meaning":"maximum_limit","kind":"limit","page":6,"location":"5.5","label":"Quiescent current","value":"400 µA","conditions":["TA = 25 °C"],"quote":"Quiescent current TA = 25 °C 400 µA"},{"field":"Quiescent current","meaning":"maximum_limit","kind":"limit","page":6,"location":"5.5","label":"Quiescent current","value":"420 µA","conditions":["TA = 25 °C"],"quote":"Quiescent current TA = 25 °C 420 µA"}]}"#.into(),
                ],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-cite".into());
        };
        let (st_bad, _reqs) = step(
            Some(st_bad),
            reply(
                *id,
                r#"{"/text":"=== page 6 ===\nQuiescent current TA = 25 °C 400 µA\nQuiescent current TA = 25 °C 420 µA"}"#,
            ),
        )?;
        assert!(
            st_bad
                .review_notes
                .iter()
                .any(|n| n.code == "ratings.conflict"),
            "same-meaning conflicting ratings must trigger ratings.conflict: {:?}",
            st_bad.review_notes
        );
        Ok(())
    }

    #[test]
    fn b9_private_use_codepoints_are_strictly_refused_in_ratings_while_mapped_unicode_passes()
    -> Result<(), String> {
        use crate::step;
        use sparksmith_generator_sdk::step::wire::Event;
        let reply = |id: u32, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc_mcp".into(),
            cut: false,
            revision: None,
            refusal: None,
        };
        // 1. PUA U+E123 in rating condition MUST be refused and never persisted.
        for bad_cond in ["For VR \u{E123} 2.5V", "For VR \u{F0B3} 2.5V"] {
            let mut st = crate::tests::started("Microchip MCP1700T-3302E/TT")?;
            st.pages.document = "mcp1700.pdf".into();
            st.pages.ratings = vec![3];
            st.manufacturer = "Microchip".into();
            st.mpn = "MCP1700T-3302E/TT".into();
            st.root_id = 30;
            st.open.clear();

            let reqs = start(&mut st);
            let [Request::Call { id, .. }] = reqs.as_slice() else {
                return Err("expected ratings-read".into());
            };
            let (st, reqs) = step(Some(st), reply(*id, "{}"))?;
            let [Request::Model { id, .. }] = reqs.as_slice() else {
                return Err("expected ratings-model".into());
            };
            let answer = format!(
                r#"{{"ratings":[{{"field":"Output current","meaning":"minimum_rating","kind":"capability","page":3,"location":"Electrical Characteristics","label":"Output Current","value":"250 mA","conditions":["{bad_cond}"],"quote":"Output Current {bad_cond} 250 mA"}}]}}"#
            );
            let (st, reqs) = step(
                Some(st),
                Event::Model {
                    id: *id,
                    answers: vec![answer],
                    handles: vec!["ans".into()],
                    refusals: Vec::new(),
                    usage: Default::default(),
                    samples: Vec::new(),
                },
            )?;
            // Must refuse PUA cleanly before persisting (omitting ratings -> pub-part with empty rows).
            assert!(
                st.ratings.rows.is_empty(),
                "PUA condition {bad_cond:?} must never be persisted: {:?}",
                st.ratings.rows
            );
            assert!(
                st.review_notes.iter().any(|n| n.code == "ratings.omitted"),
                "PUA condition {bad_cond:?} should omit ratings cleanly: {:?} / {reqs:?}",
                st.review_notes
            );
        }

        // 2. Properly mapped Unicode "For VR ≥ 2.5V" MUST pass cleanly!
        let mut st_ok = crate::tests::started("Microchip MCP1700T-3302E/TT")?;
        st_ok.pages.document = "mcp1700.pdf".into();
        st_ok.pages.ratings = vec![3];
        st_ok.manufacturer = "Microchip".into();
        st_ok.mpn = "MCP1700T-3302E/TT".into();
        st_ok.root_id = 30;
        st_ok.open.clear();

        let reqs = start(&mut st_ok);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-read".into());
        };
        let (st_ok, reqs) = step(Some(st_ok), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-model".into());
        };
        let (st_ok, reqs) = step(
            Some(st_ok),
            Event::Model {
                id: *id,
                answers: vec![
                    r#"{"ratings":[{"field":"Output current","meaning":"minimum_rating","kind":"capability","page":3,"location":"Electrical Characteristics","label":"Output Current","value":"250 mA","conditions":["For VR ≥ 2.5V"],"quote":"Output Current For VR ≥ 2.5V 250 mA"}]}"#.into(),
                ],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err(format!(
                "expected ratings-cite for mapped Unicode, got {reqs:?}"
            ));
        };
        let (st_ok, reqs) = step(
            Some(st_ok),
            reply(
                *id,
                r#"{"/text":"=== page 3 ===\nOutput Current For VR ≥ 2.5V 250 mA"}"#,
            ),
        )?;
        assert_eq!(st_ok.ratings.rows.len(), 1);
        assert!(
            matches!(reqs.as_slice(), [Request::Call { entry, dry_run: true, .. }] if entry == "library.draft_part"),
            "mapped Unicode condition should proceed to library.draft_part: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn rc3_b9_drops_only_pua_rating_and_preserves_valid_ratings() -> Result<(), String> {
        use crate::step;
        use sparksmith_generator_sdk::step::wire::Event;
        let reply = |id, view: &str| Event::Reply {
            id,
            handle: "h".into(),
            view: view.into(),
            cut: false,
            refusal: None,
            revision: None,
        };
        let mut st = crate::tests::started("TI DEMO-0814")?;
        st.pages.document = "demo.pdf".into();
        st.pages.ratings = vec![2];
        st.manufacturer = "TI".into();
        st.mpn = "DEMO-0814".into();
        st.root_id = 31;
        st.open.clear();

        let reqs = start(&mut st);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-read".into());
        };
        let (st, reqs) = step(Some(st), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-model".into());
        };
        let pua = '\u{F06D}';
        let answer = format!(
            r#"{{"ratings":[
                {{"field":"Output current","meaning":"minimum_rating","kind":"capability","page":2,"location":"Electrical Characteristics","label":"Output Current","value":"250 mA","conditions":[],"quote":"Output Current 250 mA"}},
                {{"field":"Quiescent current","meaning":"maximum_limit","kind":"limit","page":2,"location":"Ratings","label":"IQ","value":"5 uA","conditions":[],"quote":"IQ 5 {pua}A"}}
            ]}}"#
        );
        let (st, reqs) = step(
            Some(st),
            Event::Model {
                id: *id,
                answers: vec![answer],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        assert!(
            st.review_notes
                .iter()
                .any(|n| n.code == "ratings.incomplete" && n.message.contains("Quiescent current")),
            "PUA rating must be flagged in ratings.incomplete: {:?}",
            st.review_notes
        );
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err(format!(
                "valid rating must proceed to ratings-cite instead of omitting all ratings: {reqs:?}"
            ));
        };
        let (st, reqs) = step(
            Some(st),
            reply(
                *id,
                r#"{"/text":"=== page 2 ===\nOutput Current 250 mA\nIQ 5 uA"}"#,
            ),
        )?;
        assert_eq!(
            st.ratings.rows.len(),
            1,
            "only the valid rating should remain"
        );
        assert_eq!(st.ratings.rows[0].field, "Output current");
        assert!(
            matches!(reqs.as_slice(), [Request::Call { entry, dry_run: true, .. }] if entry == "library.draft_part"),
            "valid temperature rating must still be drafted: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn f4_merged_unit_rc1_inline_cond_identical_variants_and_empty_column_dashes() {
        // 1. F4 (0049@r2): merged-cell unit lookup for trailing subrow `IO = 800 mA 1.10 1.2`
        //    inheriting row unit `V` printed on earlier subrow, while refusing condition unit `mA`.
        let ldo_page = "\
Parameter Test Conditions Min Typ Max Unit
Dropout Voltage IO = 100 mA 1.00 1.15 V
IO = 800 mA 1.10 1.2";
        let mut dropout = row(
            "Dropout voltage",
            "maximum_limit",
            "1.2 V",
            "Dropout Voltage",
            4,
            "Dropout Voltage IO = 100 mA 1.00 1.15 V IO = 800 mA 1.10 1.2",
        );
        dropout.kind = "limit".into();
        dropout.conditions = vec!["IO = 800 mA".into()];
        assert!(
            cited(&dropout, ldo_page, "AMS1117-3.3"),
            "trailing subrow must inherit merged row unit V"
        );
        // Must NOT steal `mA` from `IO = 100 mA` / `IO = 800 mA`!
        let mut wrong_unit = dropout.clone();
        wrong_unit.value = "1.2 mA".into();
        assert!(
            !cited(&wrong_unit, ldo_page, "AMS1117-3.3"),
            "must not inherit condition unit mA as rating unit"
        );
        // Must NOT override an explicit conflicting unit `mV` after `1.2`.
        let conflicting_tail = "Dropout Voltage IO = 100 mA 1.00 1.15 V\nIO = 800 mA 1.10 1.2 mV";
        let mut wrong_tail = dropout.clone();
        wrong_tail.quote = "Dropout Voltage IO = 100 mA 1.00 1.15 V IO = 800 mA 1.10 1.2 mV".into();
        assert!(
            !cited(&wrong_tail, conflicting_tail, "AMS1117-3.3"),
            "must not steal earlier V when trailing subrow prints mV"
        );

        // 2. RC1 (1980): AmbiguousMultiVariant where every variant column yields identical value (`2` and `2`).
        let multi_same = "\
VariantA VariantB
MIN TYP MAX MIN TYP MAX UNIT
Quiescent current 2 2 mA";
        let mut iq_same = row(
            "Quiescent current",
            "typical",
            "2 mA",
            "Quiescent current",
            5,
            "Quiescent current 2 2 mA",
        );
        iq_same.kind = "typical".into();
        assert!(
            cited(&iq_same, multi_same, "EXR-1980"),
            "identical variant columns (2 and 2) must be accepted"
        );
        // Negative control: differing ambiguous variant columns (`2` vs `5`) must stay rejected!
        let multi_diff = "\
VariantA VariantB
MIN TYP MAX MIN TYP MAX UNIT
Quiescent current 2 5 mA";
        let mut iq_diff = iq_same.clone();
        iq_diff.quote = "Quiescent current 2 5 mA".into();
        assert!(
            !cited(&iq_diff, multi_diff, "EXR-1980"),
            "differing ambiguous variant columns (2 vs 5) must stay rejected"
        );

        // 3. RC1 (0575): inline `<SYM> = <NUM><UNIT>` test-condition fragments inside quote.
        let opamp_page = "Slew rate RL =2kΩ, CL = 100 pF 0.5 V/µs";
        let mut sr = row(
            "Slew rate",
            "typical",
            "0.5 V/µs",
            "Slew rate",
            6,
            "Slew rate RL =2kΩ, CL = 100 pF 0.5 V/µs",
        );
        sr.kind = "typical".into();
        assert!(
            cited(&sr, opamp_page, "LM324DR"),
            "inline test condition `=2kΩ, CL = 100 pF` inside quote must pass"
        );
        // Negative control: contradicting declared condition (`RL = 10 kΩ`) must fail!
        let mut sr_contra = sr.clone();
        sr_contra.conditions = vec!["RL = 10 kΩ".into()];
        assert!(
            !cited(&sr_contra, opamp_page, "LM324DR"),
            "contradicting declared RL condition must fail"
        );

        // 4. Empty-column dashes (0166 VBAT & 1208): ` - 1.65` accepted, adjacent `-1.65` / `− 3.3` rejected.
        let vbat_page = "\
Symbol Parameter Conditions Min Typ Max Unit
VBAT Backup operating voltage - 1.65 - 3.6 V";
        let mut vbat = row(
            "Supply voltage",
            "minimum_rating",
            "1.65–3.6 V",
            "VBAT",
            68,
            "VBAT Backup operating voltage - 1.65 - 3.6 V",
        );
        vbat.kind = "operating_range".into();
        assert!(
            cited(&vbat, vbat_page, "STM32F405RGT6"),
            "empty-column dash ` - 1.65 - 3.6 V` must not be treated as unary negative sign"
        );
        let adj_neg_page = "VBAT Backup operating voltage -1.65 3.6 V";
        let mut vbat_neg = vbat.clone();
        vbat_neg.quote = "VBAT Backup operating voltage -1.65 3.6 V".into();
        assert!(
            !cited(&vbat_neg, adj_neg_page, "STM32F405RGT6"),
            "immediately adjacent `-1.65` must still be rejected for positive `1.65–3.6 V`"
        );
    }

    #[test]
    fn f8a_dual_rails_per_pin_vs_total_incomplete_reasons_and_description_refinement()
    -> Result<(), String> {
        use crate::{Event, step};
        let reply = |id: u32, view: &str| Event::Reply {
            id,
            view: view.into(),
            handle: "doc_dual".into(),
            cut: false,
            revision: None,
            refusal: None,
        };

        let mut st = crate::tests::started("STMicroelectronics STM32F405RGT6")?;
        st.pages.document = "stm32f405.pdf".into();
        st.pages.ratings = vec![68];
        st.manufacturer = "STMicroelectronics".into();
        st.mpn = "STM32F405RGT6".into();
        st.description = "Initial brief find-pages description".into();
        st.root_id = 40;
        st.open.clear();

        let reqs = start(&mut st);
        let [Request::Call { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-read".into());
        };
        let (st, reqs) = step(Some(st), reply(*id, "{}"))?;
        let [Request::Model { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-model".into());
        };
        let answer = r#"{
            "description": "Arm Cortex-M4 32-bit MCU with FPU, 168 MHz, 1 MB Flash",
            "ratings": [
                {"field":"Supply voltage","meaning":"minimum_rating","kind":"operating_range","page":68,"location":"Table 14","label":"VDD","value":"1.8–3.6 V","conditions":[],"quote":"VDD Standard operating voltage 1.8 3.6 V"},
                {"field":"Supply voltage","meaning":"minimum_rating","kind":"operating_range","page":68,"location":"Table 14","label":"VBAT","value":"1.65–3.6 V","conditions":[],"quote":"VBAT Backup operating voltage - 1.65 - 3.6 V"},
                {"field":"Output current","meaning":"minimum_rating","kind":"capability","page":68,"location":"Table 13","label":"Output current per I/O pin","value":"25 mA","conditions":[],"quote":"Output current per I/O pin 25 mA"},
                {"field":"Output current","meaning":"minimum_rating","kind":"capability","page":68,"location":"Table 13","label":"Total current into VDD","value":"150 mA","conditions":[],"quote":"Total current into VDD 150 mA"},
                {"field":"Dropout voltage","meaning":"maximum_limit","kind":"limit","page":68,"location":"Table 14","label":"Dropout","value":"99 V","conditions":[],"quote":"Dropout 99 V"}
            ]
        }"#;
        let (st, reqs) = step(
            Some(st),
            Event::Model {
                id: *id,
                answers: vec![answer.into()],
                handles: vec!["ans".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        // Description from ratings must refine/supersede earlier find-pages description.
        assert_eq!(
            st.description,
            "Arm Cortex-M4 32-bit MCU with FPU, 168 MHz, 1 MB Flash"
        );
        let [Request::Data { id, .. }] = reqs.as_slice() else {
            return Err("expected ratings-cite".into());
        };
        let page_text = concat!(
            r#"{"/text":"=== page 68 ===\n"#,
            r#"Symbol Parameter Conditions Min Typ Max Unit\n"#,
            r#"VDD Standard operating voltage 1.8 3.6 V\n"#,
            r#"VBAT Backup operating voltage - 1.65 - 3.6 V\n"#,
            r#"Output current per I/O pin 25 mA\n"#,
            r#"Total current into VDD 150 mA"}"#
        );
        let (st, reqs) = step(Some(st), reply(*id, page_text))?;
        assert!(
            !st.review_notes.iter().any(|n| n.code == "ratings.conflict"),
            "distinct rails (VDD vs VBAT) and scopes (per I/O pin vs total) must not conflict: {:?}",
            st.review_notes
        );
        assert_eq!(
            st.ratings.rows.len(),
            4,
            "all 4 distinct scoped ratings must be kept"
        );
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
        assert!(
            params.contains("1.8–3.6 V") && params.contains("1.65–3.6 V"),
            "{params}"
        );
        assert!(
            params.contains("25 mA") && params.contains("150 mA"),
            "{params}"
        );
        assert!(
            params.contains(r#""VDD""#) && params.contains(r#""VBAT""#),
            "{params}"
        );
        // Dropped rating must be named with field, value, and reason in ratings.incomplete!
        let incomplete = st
            .review_notes
            .iter()
            .find(|n| n.code == "ratings.incomplete")
            .ok_or("expected ratings.incomplete flag for dropped Dropout 99 V")?;
        assert!(
            incomplete.message.contains("Dropout voltage")
                && incomplete.message.contains("99 V")
                && incomplete.message.contains("quote not found"),
            "ratings.incomplete must name dropped field, value, and reason: {}",
            incomplete.message
        );
        Ok(())
    }

    #[test]
    fn rc2_attached_units_ac_dc_inequalities_dot_leaders_brackets_split_bus_blank_quotes() {
        // 1. Space between number and unit (`48 V` vs `48V`, `-20 V` vs `-20V`, `12 V` vs `12 Vdc` / `12Vdc`).
        let mut v_48 = row(
            "Rated voltage",
            "minimum_rating",
            "48 V",
            "Reverse voltage",
            2,
            "Reverse voltage 48V",
        );
        v_48.kind = "capability".into();
        assert!(cited(&v_48, "VR Reverse voltage 48V", "D48"));

        let mut v_neg20 = row(
            "Drain-source voltage (VDS)",
            "minimum_rating",
            "-20 V",
            "Drain-source voltage",
            2,
            "Drain-source voltage -20V",
        );
        v_neg20.kind = "capability".into();
        assert!(cited(&v_neg20, "VDS Drain-source voltage -20V", "FET20"));

        let mut v_12dc = row(
            "Input voltage",
            "exact_nominal",
            "12 V",
            "Coil voltage",
            2,
            "Coil voltage 12 Vdc",
        );
        v_12dc.kind = "nominal".into();
        assert!(cited(&v_12dc, "Coil voltage 12 Vdc", "RLY12"));
        let mut v_12dc_tight = v_12dc.clone();
        v_12dc_tight.quote = "Coil voltage 12Vdc".into();
        assert!(cited(&v_12dc_tight, "Coil voltage 12Vdc", "RLY12"));

        // Negative controls: Vpp / mV stay strictly rejected.
        let bad_vpp = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output",
            2,
            "Output 3.3Vpp",
        );
        assert!(!cited(&bad_vpp, "Output 3.3Vpp", "EXR-6"));
        let bad_mv = row(
            "Output voltage",
            "exact_nominal",
            "3.3 V",
            "Output",
            2,
            "Output 3.3mV",
        );
        assert!(!cited(&bad_mv, "Output 3.3mV", "EXR-6"));

        // 2. `≤`/`<` on `maximum_limit` and `≥`/`>` on `minimum_rating`.
        let mut rds_max = row(
            "On-resistance (RDS(on))",
            "maximum_limit",
            "0.48 Ω",
            "On-state resistance",
            3,
            "On-state resistance ≤0.48Ω",
        );
        rds_max.kind = "limit".into();
        assert!(cited(&rds_max, "RDS(on) On-state resistance ≤0.48Ω", "SW1"));
        let mut le_wrong_meaning = row(
            "Current limit",
            "minimum_rating",
            "0.48 A",
            "Current limit",
            3,
            "Current limit ≤0.48A",
        );
        le_wrong_meaning.kind = "limit".into();
        assert!(!cited(&le_wrong_meaning, "Current limit ≤0.48A", "SW1"));

        let mut vmin_ge = row(
            "Supply voltage",
            "minimum_rating",
            "1.8 V",
            "Supply voltage",
            3,
            "Supply voltage ≥1.8V",
        );
        vmin_ge.kind = "operating_range".into();
        assert!(cited(&vmin_ge, "VDD Supply voltage ≥1.8V", "IC1"));
        let mut ge_wrong_meaning = row(
            "Dropout voltage",
            "maximum_limit",
            "1.8 V",
            "Dropout voltage",
            3,
            "Dropout voltage ≥1.8V",
        );
        ge_wrong_meaning.kind = "limit".into();
        assert!(!cited(&ge_wrong_meaning, "Dropout voltage ≥1.8V", "IC1"));

        // 3. Dot leaders (`2568` `....0 °C to +70 °C`).
        let mut temp_dots = row(
            "Operating temperature",
            "minimum_rating",
            "0 to +70 °C",
            "Operating temperature",
            4,
            "Operating temperature ....0 °C to +70 °C",
        );
        temp_dots.kind = "operating_range".into();
        assert!(cited(
            &temp_dots,
            "Operating temperature ....0 °C to +70 °C",
            "PART2568"
        ));

        // 4. Square-bracket footnotes (`0668` `[1]`).
        let mut brk = row(
            "Supply voltage",
            "minimum_rating",
            "1.8–3.6 V",
            "Supply voltage",
            5,
            "Supply voltage 1.8 3.6 [1] V",
        );
        brk.kind = "operating_range".into();
        assert!(cited(&brk, "VDD Supply voltage 1.8 3.6 [1] V", "PART0668"));

        // 5. Split `I\n2C` (`0668`).
        let mut split_i2c = row(
            "Quiescent current",
            "typical",
            "1.5 mA",
            "Supply current",
            5,
            "Supply current I 2C active 1.5 mA",
        );
        split_i2c.kind = "typical".into();
        assert!(cited(
            &split_i2c,
            "Supply current I\n2C active 1.5 mA",
            "PART0668"
        ));

        // 6. Blank line inside verbatim quote (`1792` `DC Blocking Voltage\n\nVRRM\nVRWM\nVR\n30 V`).
        let mut vrrm = row(
            "Rated voltage",
            "minimum_rating",
            "30 V",
            "DC Blocking Voltage",
            1,
            "DC Blocking Voltage VRRM VRWM VR 30 V",
        );
        vrrm.kind = "capability".into();
        let page_one_blank = "DC Blocking Voltage\n\nVRRM\nVRWM\nVR\n30 V";
        assert!(cited(&vrrm, page_one_blank, "BAT54"));
        // 2 consecutive blank lines must NOT be bridged.
        let page_two_blanks = "DC Blocking Voltage\n\n\nVRRM\nVRWM\nVR\n30 V";
        assert!(!cited(&vrrm, page_two_blanks, "BAT54"));
    }

    #[test]
    fn rc2_per_rating_isolation_on_check_refusal_and_full_omitted_reasons() -> Result<(), String> {
        use crate::{Event, step};
        use sparksmith_generator_sdk::step::wire::Refusal;

        let mut st = crate::tests::started("Omron G5V-1")?;
        st.pages.document = "g5v1.pdf".into();
        st.pages.ratings = vec![2];
        st.manufacturer = "Omron".into();
        st.mpn = "G5V-1".into();
        st.root_id = 50;
        st.open.clear();

        // Seed two verified ratings in state and simulate batch `ratings-check` refusal.
        let mut r_good = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to +70 °C",
            "Ambient operating temperature",
            2,
            "Ambient operating temperature -40 to +70 °C",
        );
        r_good.kind = "operating_range".into();
        let mut r_bad = row(
            "Input voltage",
            "exact_nominal",
            "12 Vdc",
            "Rated voltage",
            2,
            "Rated voltage 12 Vdc",
        );
        r_bad.kind = "nominal".into();
        st.ratings.rows = vec![r_bad.clone(), r_good.clone()];
        let check_reqs = ask(&mut st, "ratings-check", Phase::PartDraft);
        let [
            Request::Call {
                id: batch_id,
                dry_run: true,
                ..
            },
        ] = check_reqs.as_slice()
        else {
            return Err(format!("expected batch ratings-check: {check_reqs:?}"));
        };

        // 1. Batch fails -> enters probe mode on first rating (`12 Vdc`).
        let (st, probe1_reqs) = step(
            Some(st),
            Event::Reply {
                id: *batch_id,
                handle: String::new(),
                view: "{}".into(),
                cut: false,
                revision: None,
                refusal: Some(Refusal {
                    code: "rating.bad_unit".into(),
                    message: "unknown unit Vdc".into(),
                }),
            },
        )?;
        assert!(st.ratings.probing);
        assert_eq!(st.ratings.rows.len(), 1);
        assert_eq!(st.ratings.rows[0].value, "12 Vdc");
        let [
            Request::Call {
                id: p1_id,
                params: p1_params,
                dry_run: true,
                ..
            },
        ] = probe1_reqs.as_slice()
        else {
            return Err(format!("expected probe 1 ratings-check: {probe1_reqs:?}"));
        };
        assert!(p1_params.contains("12 Vdc") && !p1_params.contains("-40 to +70"));

        // 2. Probe 1 fails (`12 Vdc`) -> advances to probe 2 (`-40 to +70 °C`).
        let (st, probe2_reqs) = step(
            Some(st),
            Event::Reply {
                id: *p1_id,
                handle: String::new(),
                view: "{}".into(),
                cut: false,
                revision: None,
                refusal: Some(Refusal {
                    code: "rating.bad_unit".into(),
                    message: "unknown unit Vdc".into(),
                }),
            },
        )?;
        assert!(st.ratings.probing);
        assert_eq!(st.ratings.rows.len(), 1);
        assert_eq!(st.ratings.rows[0].value, "-40 to +70 °C");
        let [
            Request::Call {
                id: p2_id,
                params: p2_params,
                dry_run: true,
                ..
            },
        ] = probe2_reqs.as_slice()
        else {
            return Err(format!("expected probe 2 ratings-check: {probe2_reqs:?}"));
        };
        assert!(p2_params.contains("-40 to +70") && !p2_params.contains("12 Vdc"));

        // 3. Probe 2 succeeds -> keeps valid rating, flags rejected rating with engine reason, proceeds to pub-part!
        let (st, done_reqs) = step(
            Some(st),
            Event::Reply {
                id: *p2_id,
                handle: String::new(),
                view: "{}".into(),
                cut: false,
                revision: None,
                refusal: None,
            },
        )?;
        assert!(!st.ratings.probing);
        assert_eq!(st.ratings.rows.len(), 1);
        assert_eq!(st.ratings.rows[0].value, "-40 to +70 °C");
        assert!(
            done_reqs.iter().any(|r| matches!(r, Request::Call { entry, dry_run: false, .. } if entry == "library.draft_part")),
            "valid rating must proceed to pub-part: {done_reqs:?}"
        );
        let inc = st
            .review_notes
            .iter()
            .find(|n| n.code == "ratings.incomplete")
            .ok_or("expected ratings.incomplete with exact engine refusal")?;
        assert!(
            inc.message.contains("Input voltage")
                && inc.message.contains("12 Vdc")
                && inc.message.contains("unknown unit Vdc"),
            "ratings.incomplete must include rejected rating and exact engine reason: {}",
            inc.message
        );

        // 4. All rows dropped in `ratings-cite` -> `ratings.omitted` still includes full `dropped_reasons`!
        let mut st_empty = crate::tests::started("EmptyPart")?;
        st_empty.pages.document = "empty.pdf".into();
        st_empty.pages.ratings = vec![2];
        st_empty.mpn = "EmptyPart".into();
        st_empty.ratings.rows = vec![row(
            "Output voltage",
            "exact_nominal",
            "99 V",
            "Supply",
            2,
            "Supply 99 V",
        )];
        let _ = replied(
            &mut st_empty,
            "ratings-cite",
            String::new(),
            r#"{"/text":"=== page 2 ===\nUnrelated text only"}"#,
            None,
        );
        let omitted = st_empty
            .review_notes
            .iter()
            .find(|n| n.code == "ratings.omitted")
            .ok_or("expected ratings.omitted flag")?;
        assert!(
            omitted.message.contains("Output voltage (99 V)")
                && omitted.message.contains("quote not found"),
            "ratings.omitted must include dropped_reasons even when rows is empty: {}",
            omitted.message
        );
        Ok(())
    }

    #[test]
    fn rc3_2_note_refs_and_wildcard_family_grade_matching() {
        // 1. Should Fix #4a (`1621`, `2505`, `3039`): Note/Ref/Table/Figure numbers are
        //    excluded from column extraction, including comma lists like `Note 1, 2`.
        let page_1621 = "Parameter  Min  Max  Unit\nSupply Voltage  Note 1  2.7  5.5  V";
        let r_1621 = row(
            "Supply voltage",
            "minimum_rating",
            "2.7–5.5 V",
            "Supply Voltage",
            1,
            "Supply Voltage Note 1 2.7 5.5 V",
        );
        assert!(cited(&r_1621, page_1621, "PART1621"));

        let page_1621_list = "Parameter  Min  Max  Unit\nSupply Voltage  Note 1, 2  2.7  5.5  V";
        let r_1621_list = row(
            "Supply voltage",
            "minimum_rating",
            "2.7–5.5 V",
            "Supply Voltage",
            1,
            "Supply Voltage Note 1, 2 2.7 5.5 V",
        );
        assert!(cited(&r_1621_list, page_1621_list, "PART1621"));

        let page_2505 = "Parameter  Min  Max  Unit\nOperating Voltage  Note 7  1.8  5.5  V";
        let r_2505 = row(
            "Supply voltage",
            "minimum_rating",
            "1.8–5.5 V",
            "Operating Voltage",
            1,
            "Operating Voltage Note 7 1.8 5.5 V",
        );
        assert!(cited(&r_2505, page_2505, "PART2505"));

        let page_3039 = "Parameter  Min  Typ  Max  Unit\nShutdown Current  Note 3  0.005  1  µA";
        let r_3039_typ = row(
            "Quiescent current",
            "typical",
            "0.005 µA",
            "Shutdown Current",
            1,
            "Shutdown Current Note 3 0.005 1 µA",
        );
        let r_3039_max = row(
            "Quiescent current",
            "maximum_limit",
            "1 µA",
            "Shutdown Current",
            1,
            "Shutdown Current Note 3 0.005 1 µA",
        );
        assert!(cited(&r_3039_typ, page_3039, "PART3039"));
        assert!(cited(&r_3039_max, page_3039, "PART3039"));

        // 2. Should Fix #4b (`2300`): wildcard family code in preceding clause (`TL43xxI`
        //    matching prefix `TL431BI` of `TL431BIDBZR`) passes for matching grade and
        //    strictly refuses competing grades (`TL431BCDBZR`, `TL431BQDBZR`).
        let page_2300_short =
            "the TL43xxI devices are\ncharacterized for operation from –40°C to 85°C";
        let r_2300 = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 85 °C",
            "operation",
            1,
            "characterized for operation from –40°C to 85°C",
        );
        assert!(
            cited(&r_2300, page_2300_short, "TL431BIDBZR"),
            "TL43xxI preceding clause must pass for TL431BIDBZR"
        );
        assert!(
            !cited(&r_2300, page_2300_short, "TL431BCDBZR"),
            "TL43xxI preceding clause must refuse competing grade TL431BCDBZR"
        );

        let page_2300_full = "\
The TL43xxC devices are characterized for operation from 0°C to 70°C, the TL43xxI devices are
characterized for operation from –40°C to 85°C.
The TL43xxQ devices are characterized for operation from –40°C to 125°C.";
        assert!(
            cited(&r_2300, page_2300_full, "TL431BIDBZR"),
            "TL43xxI after comma must pass for TL431BIDBZR despite competing sibling lines"
        );
        assert!(
            !cited(&r_2300, page_2300_full, "TL431BCDBZR"),
            "TL43xxI must refuse TL431BCDBZR"
        );
        let r_2300_c = row(
            "Operating temperature",
            "minimum_rating",
            "0 to 70 °C",
            "operation",
            1,
            "The TL43xxC devices are characterized for operation from 0°C to 70°C",
        );
        assert!(
            !cited(&r_2300_c, page_2300_full, "TL431BIDBZR"),
            "competing TL43xxC range must stay rejected for TL431BIDBZR"
        );
        let r_2300_q = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 125 °C",
            "operation",
            1,
            "The TL43xxQ devices are characterized for operation from –40°C to 125°C",
        );
        assert!(
            !cited(&r_2300_q, page_2300_full, "TL431BIDBZR"),
            "competing TL43xxQ range must stay rejected for TL431BIDBZR"
        );
    }

    #[test]
    fn g7_wildcard_hyphen_segments_cross_line_figure_footnote_headers_and_two_col_limits()
    -> Result<(), String> {
        // 1. MCP7383X-2 vs MCP73831T-2ACI/OT (0126, 0943, 1432, 2057) + strict negative controls.
        assert!(matches_mpn("MCP7383X-2", "MCP73831T-2ACI/OT"));
        assert!(!is_competing_wildcard_family(
            "MCP7383X-2",
            "MCP73831T-2ACI/OT"
        ));
        assert!(!matches_mpn("MCP7383X-3", "MCP73831T-2ACI/OT"));
        assert!(is_competing_wildcard_family(
            "MCP7383X-3",
            "MCP73831T-2ACI/OT"
        ));
        assert!(!matches_mpn("MCP7383X-4", "MCP73831T-2ACI/OT"));
        assert!(!matches_mpn("MCP7383X-2", "MCP73831T-20ACI/OT"));
        assert!(!matches_mpn("TL43xxC", "TL431BIDBZR"));
        assert!(!matches_mpn("TL43xxQ", "TL431BIDBZR"));

        let page_mcp = "\
Parameter Sym Min Typ Max Units Conditions
Regulated Output Voltage VREG 4.168 4.20 4.232 V MCP7383X-2
Regulated Output Voltage VREG 4.318 4.35 4.382 V MCP7383X-3";
        let r_mcp_ok = row(
            "Output voltage",
            "exact_nominal",
            "4.20 V",
            "Regulated Output Voltage",
            3,
            "Regulated Output Voltage VREG 4.168 4.20 4.232 V MCP7383X-2",
        );
        assert!(cited(&r_mcp_ok, page_mcp, "MCP73831T-2ACI/OT"));
        let r_mcp_wrong = row(
            "Output voltage",
            "exact_nominal",
            "4.35 V",
            "Regulated Output Voltage",
            3,
            "Regulated Output Voltage VREG 4.318 4.35 4.382 V MCP7383X-3",
        );
        assert!(!cited(&r_mcp_wrong, page_mcp, "MCP73831T-2ACI/OT"));

        // 2. Cross-line `Figure\n2 4.5 Ω` (2279) must NOT treat `2` on the next line as a figure ref,
        //    while same-line `Note 1`, `Note 1, 2`, `Note 3`, `See Note 4` remain filtered.
        let page_2279 = "\
Parameter Sym Min Typ Max Units
On-Resistance RON Figure
2 4.5 Ω";
        let r_2279 = row(
            "On-resistance (RDS(on))",
            "maximum_limit",
            "4.5 Ω",
            "On-Resistance",
            5,
            "On-Resistance RON Figure 2 4.5 Ω",
        );
        assert!(cited(&r_2279, page_2279, "PART2279"));
        let r_2279_typ = row(
            "On-resistance (RDS(on))",
            "typical",
            "2 Ω",
            "On-Resistance",
            5,
            "On-Resistance RON Figure 2 4.5 Ω",
        );
        assert!(cited(&r_2279_typ, page_2279, "PART2279"));
        // Same-line `Note 1 2.7 5.5 V` and `See Note 4 18 30 V` stay filtered!
        let page_same_line_note = "\
Parameter Sym Min Max Unit
Supply Voltage VDD Note 1 2.7 5.5 V
Supply Voltage VCC See Note 4 18 30 V";
        let r_note1 = row(
            "Supply voltage",
            "minimum_rating",
            "2.7–5.5 V",
            "Supply Voltage",
            1,
            "Supply Voltage VDD Note 1 2.7 5.5 V",
        );
        assert!(cited(&r_note1, page_same_line_note, "PARTNOTE"));
        let r_note4 = row(
            "Supply voltage",
            "minimum_rating",
            "18–30 V",
            "Supply Voltage",
            1,
            "Supply Voltage VCC See Note 4 18 30 V",
        );
        assert!(cited(&r_note4, page_same_line_note, "PARTNOTE"));

        // 3. `TYP‡` (0683) and `Min.`/`Typ.`/`Max.` (0680) + `0009` wrong-column enforcement.
        let page_0683 = "\
PARAMETER CONDITIONS MIN TYP‡ MAX UNIT
Quiescent Current TA = 25 °C 18 25 mA
Gain-Bandwidth Product TA = 25 °C 35 50 MHz";
        let mut r_0683_iq = row(
            "Quiescent current",
            "typical",
            "18 mA",
            "Quiescent Current",
            6,
            "Quiescent Current TA = 25 °C 18 25 mA",
        );
        r_0683_iq.conditions = vec!["TA = 25 °C".into()];
        assert!(cited(&r_0683_iq, page_0683, "PART0683"));
        let mut r_0683_gbw = row(
            "Gain-bandwidth product",
            "typical",
            "35 MHz",
            "Gain-Bandwidth Product",
            8,
            "Gain-Bandwidth Product TA = 25 °C 35 50 MHz",
        );
        r_0683_gbw.conditions = vec!["TA = 25 °C".into()];
        assert!(cited(&r_0683_gbw, page_0683, "PART0683"));
        // Wrong column on 0683: 18 mA cannot be maximum_limit when 25 mA is max.
        let mut r_0683_bad_max = r_0683_iq.clone();
        r_0683_bad_max.meaning = "maximum_limit".into();
        assert!(!cited(&r_0683_bad_max, page_0683, "PART0683"));

        // 0680: `Min. Typ. Max.` ending with `.` must be recognized!
        let page_0680 = "\
Parameter Symbol Min. Typ. Max.
Dropout Voltage VDO 0.45 1.2 V";
        let r_0680_bad_max = row(
            "Dropout voltage",
            "maximum_limit",
            "0.45 V",
            "Dropout Voltage",
            4,
            "Dropout Voltage VDO 0.45 1.2 V",
        );
        assert!(!cited(&r_0680_bad_max, page_0680, "PART0680"));
        let r_0680_ok_max = row(
            "Dropout voltage",
            "maximum_limit",
            "1.2 V",
            "Dropout Voltage",
            4,
            "Dropout Voltage VDO 0.45 1.2 V",
        );
        assert!(cited(&r_0680_ok_max, page_0680, "PART0680"));
        let r_0680_ok_typ = row(
            "Dropout voltage",
            "typical",
            "0.45 V",
            "Dropout Voltage",
            4,
            "Dropout Voltage VDO 0.45 1.2 V",
        );
        assert!(cited(&r_0680_ok_typ, page_0680, "PART0680"));
        let page_0680_freq = "\
Parameter Symbol Min. Typ. Max.
Frequency fCLK 0.45 1.2 MHz";
        let r_0680_bad_min = row(
            "Frequency",
            "minimum_rating",
            "1.2 MHz",
            "Frequency",
            4,
            "Frequency fCLK 0.45 1.2 MHz",
        );
        assert!(!cited(&r_0680_bad_min, page_0680_freq, "PART0680"));

        // 0009: 0.7 V max rejected, 1 V min rejected, 0.7 V typ accepted, 1 V max accepted.
        let page_0009 = "\
Parameter Symbol Min Typ Max Unit
Forward Voltage VF 0.7 1 V";
        let r_0009_bad_max = row(
            "Forward voltage",
            "maximum_limit",
            "0.7 V",
            "Forward Voltage",
            2,
            "Forward Voltage VF 0.7 1 V",
        );
        assert!(!cited(&r_0009_bad_max, page_0009, "PART0009"));
        let r_0009_ok_typ = row(
            "Forward voltage",
            "typical",
            "0.7 V",
            "Forward Voltage",
            2,
            "Forward Voltage VF 0.7 1 V",
        );
        assert!(cited(&r_0009_ok_typ, page_0009, "PART0009"));
        let r_0009_ok_max = row(
            "Forward voltage",
            "maximum_limit",
            "1 V",
            "Forward Voltage",
            2,
            "Forward Voltage VF 0.7 1 V",
        );
        assert!(cited(&r_0009_ok_max, page_0009, "PART0009"));

        // 4. Streaming & pre-normalization via `replied("ratings-cite")` on large multi-page doc (1812).
        let mut big_page = String::from("=== page 1 ===\nParameter Sym Min Typ Max Unit\n");
        for i in 0..120 {
            big_page.push_str(&format!("Dummy Row {i} SYM{i} 1 2 3 mV\n\n"));
        }
        big_page.push_str("Supply Voltage VCC 2.7 3.3 5.5 V\n");
        big_page.push_str("Quiescent Current IQ 18 25 mA\n");
        let mut st = crate::tests::started("PART1812")?;
        st.pages.document = "big.pdf".into();
        st.pages.ratings = vec![1];
        st.mpn = "PART1812".into();
        st.ratings.rows = vec![
            row(
                "Supply voltage",
                "minimum_rating",
                "2.7–5.5 V",
                "Supply Voltage",
                1,
                "Supply Voltage VCC 2.7 3.3 5.5 V",
            ),
            row(
                "Quiescent current",
                "maximum_limit",
                "25 mA",
                "Quiescent Current",
                1,
                "Quiescent Current IQ 18 25 mA",
            ),
        ];
        let view = json(&alloc::collections::BTreeMap::from([(
            "/text",
            big_page.as_str(),
        )]));
        let reqs = replied(&mut st, "ratings-cite", "blob:big".into(), &view, None);
        assert_eq!(st.ratings.rows.len(), 2);
        assert!(
            reqs.iter()
                .any(|r| matches!(r, Request::Call { entry, .. } if entry == "library.draft_part"))
        );
        Ok(())
    }

    #[test]
    fn rc2_must_fix_4c_0683_exact_hayro_page_7_icc_typical_and_max() {
        // Exact hayro-extracted text of 0683@r1 (TI SN74LS165A) page 7, where
        // intermediate data rows (`VOH VCC = MIN, ..., VIL = MAX`, `VOL VCC = MIN, ..., VIL = MAX V`)
        // previously masked the real `MIN TYP‡ MAX MIN TYP‡ MAX` header above them.
        let page_0683_p7 = "\
SN54165, SN54LS165A, SN74165, SN74LS165A
PARALLEL-LOAD 8-BIT SHIFT REGISTERS

electrical characteristics over recommended operating free-air temperature range (unless
otherwise noted)

PARAMETER TEST CONDITIONS† SN54LS165A SN74LS165A
PARAMETER TEST CONDITIONS† UNIT
MIN TYP‡ MAX MIN TYP‡ MAX
UNIT

VIK VCC = MIN, II = –18 mA –1.5 –1.5 V
VOH VCC = MIN, VIH = 2 V, VIL = MAX, IOH = –0.4 mA 2.5 3.5 2.7 3.5 V

VOL VCC = MIN VIH = 2 V VIL = MAX
IOL = 4 mA 0.25 0.4 0.25 0.4
VOL VCC = MIN, VIH = 2 V, VIL = MAX V
IOL = 8 mA 0.35 0.5
V

II VCC = MAX, VI = 7 V 0.1 0.1 mA
IIH VCC = MAX, VI = 2.7 V 20 20 µA
IIL VCC = MAX, VI = 0.4 V –0.4 –0.4 mA
IOS§ VCC = MAX –20 –100 –20 –100 mA
ICC VCC = MAX, See Note 4 18 30 18 30 mA
NOTE 4. With the outputs open, CLK INH and CLK at 4.5 V, and a clock pulse applied to SH/LD, ICC is measured first with the parallel inputs
at 4.5 V, then with the parallel inputs grounded.";

        let mut r_typ = row(
            "Quiescent current",
            "typical",
            "18 mA",
            "ICC",
            7,
            "ICC VCC = MAX, See Note 4 18 30 18 30 mA",
        );
        r_typ.kind = "typical".into();
        r_typ.conditions = vec!["See Note 4".into()];
        assert!(
            cited(&r_typ, page_0683_p7, "SN74LS165ADR"),
            "0683@r1 18 mA typical must pass against exact hayro p. 7"
        );

        let mut r_max = row(
            "Quiescent current",
            "maximum_limit",
            "30 mA",
            "ICC",
            7,
            "ICC VCC = MAX, See Note 4 18 30 18 30 mA",
        );
        r_max.kind = "limit".into();
        r_max.conditions = vec!["VCC = MAX".into(), "See Note 4".into()];
        assert!(
            cited(&r_max, page_0683_p7, "SN74LS165ADR"),
            "0683@r1 30 mA max must pass against exact hayro p. 7"
        );

        // Wrong column: 18 mA claimed as maximum_limit must stay strictly refused!
        let mut r_bad_max = r_typ.clone();
        r_bad_max.meaning = "maximum_limit".into();
        r_bad_max.kind = "limit".into();
        assert!(
            !cited(&r_bad_max, page_0683_p7, "SN74LS165ADR"),
            "0683@r1 18 mA claimed as maximum_limit must stay refused"
        );

        // Wrong-column regression guard: 0009 (0.7 V max) & 0680 (0.45 V max) stay refused!
        let page_0009 = "Parameter Symbol Min Typ Max Unit\nForward Voltage VSD 0.7 1.2 V";
        let r_0009_bad = row(
            "Forward voltage",
            "maximum_limit",
            "0.7 V",
            "VSD",
            2,
            "Forward Voltage VSD 0.7 1.2 V",
        );
        assert!(!cited(&r_0009_bad, page_0009, "PART0009"));

        let page_0680 =
            "Parameter Symbol Min Typ Max Unit\nGate Threshold Voltage VGS(th) 0.45 0.7 1.0 V";
        let r_0680_bad = row(
            "Gate threshold voltage (VGS(th))",
            "maximum_limit",
            "0.45 V",
            "VGS(th)",
            4,
            "Gate Threshold Voltage VGS(th) 0.45 0.7 1.0 V",
        );
        assert!(!cited(&r_0680_bad, page_0680, "PART0680"));
    }

    #[test]
    fn h1_class1_and_class2_capability_upper_bounds_and_negative_controls() {
        // Class 1 (0339): `IOUT Output current 0 500 mA` under `MIN NOM MAX UNIT`.
        let page_0339 = "\
5.3 Recommended Operating Conditions
MIN NOM MAX UNIT
IOUT Output current 0 500 mA";
        let mut r_0339 = row(
            "Rated current",
            "minimum_rating",
            "500 mA",
            "Output current",
            4,
            "IOUT Output current 0 500 mA",
        );
        r_0339.kind = "capability".into();
        assert!(
            cited(&r_0339, page_0339, "TLV75533PDBVR"),
            "0339: 500 mA capability on `0 500 mA` must pass"
        );

        // Class 1 (pure `Min Max` table without Typ/Nom header, lo > 0).
        let page_min_max = "Parameter Min Max Unit\nIOUT Output current 10 500 mA";
        let mut r_min_max = row(
            "Rated current",
            "minimum_rating",
            "500 mA",
            "Output current",
            4,
            "IOUT Output current 10 500 mA",
        );
        r_min_max.kind = "capability".into();
        assert!(
            cited(&r_min_max, page_min_max, "LDO500"),
            "pure Min/Max table capability upper bound must pass"
        );

        // Class 1 (explicit blank Typ column with dash under `Min Typ Max`).
        let page_blank_typ = "Parameter Min Typ Max Unit\nIOUT Output current 10 — 500 mA";
        let mut r_blank_typ = row(
            "Rated current",
            "minimum_rating",
            "500 mA",
            "Output current",
            4,
            "IOUT Output current 10 — 500 mA",
        );
        r_blank_typ.kind = "capability".into();
        assert!(
            cited(&r_blank_typ, page_blank_typ, "LDO500"),
            "blank Typ column capability upper bound must pass"
        );

        // Class 2 (2197, 1606, 1180): signed reverse stand-off voltage (lo <= 0).
        let page_2197 = "\
PARAMETER TEST CONDITIONS DEVICE MIN TYP MAX UNIT
VRWM Reverse stand-off voltage –24 24 V";
        let mut r_2197 = row(
            "Rated voltage",
            "minimum_rating",
            "24 V",
            "Reverse stand-off voltage",
            6,
            "VRWM Reverse stand-off voltage –24 24 V",
        );
        r_2197.kind = "capability".into();
        assert!(cited(&r_2197, page_2197, "ESD2CAN24-Q1"));

        let page_1606 = "\
PARAMETER TEST CONDITIONS MIN TYP MAX UNIT
VRWM Reverse Stand-off Voltage -0.5 22 V";
        let mut r_1606 = row(
            "Rated voltage",
            "minimum_rating",
            "22 V",
            "Reverse Stand-off Voltage",
            5,
            "VRWM Reverse Stand-off Voltage -0.5 22 V",
        );
        r_1606.kind = "capability".into();
        assert!(cited(&r_1606, page_1606, "TVS2200DRVR"));

        let page_1180 = "\
PARAMETER TEST CONDITIONS MIN TYP MAX UNIT
VRWM Reverse stand-off voltage IIO < 10 nA –3.6 3.6 V";
        let mut r_1180 = row(
            "Rated voltage",
            "minimum_rating",
            "3.6 V",
            "Reverse stand-off voltage",
            5,
            "VRWM Reverse stand-off voltage IIO < 10 nA –3.6 3.6 V",
        );
        r_1180.kind = "capability".into();
        r_1180.conditions = vec!["IIO < 10 nA".into()];
        assert!(cited(&r_1180, page_1180, "TPD4E02B04DQAR"));

        // Negative controls: `0009`, `0680`, `r_0680_bad_min`, and `Current limit` (`limit`) stay refused!
        let page_0009 = "Parameter Symbol Min Typ Max Unit\nForward Voltage VF 0.7 1 V";
        assert!(!cited(
            &row(
                "Forward voltage",
                "maximum_limit",
                "0.7 V",
                "Forward Voltage",
                2,
                "Forward Voltage VF 0.7 1 V",
            ),
            page_0009,
            "PART0009",
        ));

        let page_0680 = "Parameter Symbol Min. Typ. Max.\nDropout Voltage VDO 0.45 1.2 V";
        assert!(!cited(
            &row(
                "Dropout voltage",
                "maximum_limit",
                "0.45 V",
                "Dropout Voltage",
                4,
                "Dropout Voltage VDO 0.45 1.2 V",
            ),
            page_0680,
            "PART0680",
        ));

        let page_0680_freq = "Parameter Symbol Min. Typ. Max.\nFrequency fCLK 0.45 1.2 MHz";
        assert!(
            !cited(
                &row(
                    "Frequency",
                    "minimum_rating",
                    "1.2 MHz",
                    "Frequency",
                    4,
                    "Frequency fCLK 0.45 1.2 MHz",
                ),
                page_0680_freq,
                "PART0680",
            ),
            "r_0680_bad_min (Min. Typ. Max. with lo=0.45 > 0, no blank dash) must stay refused"
        );

        let page_clim = "Parameter Min Max Unit\nCurrent limit 900 1500 mA";
        let mut r_clim_bad = row(
            "Current limit",
            "minimum_rating",
            "1500 mA",
            "Current limit",
            4,
            "Current limit 900 1500 mA",
        );
        r_clim_bad.kind = "limit".into();
        assert!(
            !cited(&r_clim_bad, page_clim, "LDO500"),
            "Current limit (kind=limit) must not accept upper bound as minimum_rating"
        );
    }

    #[test]
    fn h1_class3_condition_column_groups_and_multi_diff_negative_control() {
        // 0670 / 1152 / 1410 / 1509 / 1551 / 2335 / 2700 (ATtiny1616 External Clock).
        let page_0670 = "\
Table 36-15. External Clock Characteristics

Symbol Description Condition VDD = [1.8, 5.5]V VDD = [2.7, 5.5]V VDD = [4.5, 5.5]V Unit

Min. Max. Min. Max. Min. Max.

fCLCL Frequency 0 5.0 0.0 10.0 0.0 20.0 MHz";
        let mut r_0670_max = row(
            "Frequency",
            "maximum_limit",
            "20.0 MHz",
            "Frequency",
            513,
            "fCLCL Frequency 0 5.0 0.0 10.0 0.0 20.0 MHz",
        );
        r_0670_max.kind = "limit".into();
        assert!(cited(&r_0670_max, page_0670, "ATtiny1616-MNR"));

        let mut r_0670_cap = r_0670_max.clone();
        r_0670_cap.meaning = "minimum_rating".into();
        r_0670_cap.kind = "capability".into();
        assert!(cited(&r_0670_cap, page_0670, "ATtiny1616-MNR"));

        let mut r_0670_10 = r_0670_max.clone();
        r_0670_10.value = "10.0 MHz".into();
        assert!(cited(&r_0670_10, page_0670, "ATtiny1616-MNR"));

        // Wrong column on ConditionGroups: `0 MHz` claimed as maximum_limit must stay refused!
        let mut r_0670_bad = r_0670_max.clone();
        r_0670_bad.value = "0 MHz".into();
        assert!(!cited(&r_0670_bad, page_0670, "ATtiny1616-MNR"));

        // 0726 (Sensirion I2C modes).
        let page_0726 = "\
Parameter Symbol Conditions Standard-mode Fast-mode Fast-mode Plus Units
Min. Max. Min. Max. Min. Max.
SCL clock frequency fSCL - 0 100 0 400 0 1000 kHz";
        let mut r_0726 = row(
            "Frequency",
            "maximum_limit",
            "1000 kHz",
            "SCL clock frequency",
            5,
            "SCL clock frequency fSCL - 0 100 0 400 0 1000 kHz",
        );
        r_0726.kind = "limit".into();
        assert!(cited(&r_0726, page_0726, "3.000.047"));

        let mut r_0726_bad = r_0726.clone();
        r_0726_bad.value = "0 kHz".into();
        assert!(!cited(&r_0726_bad, page_0726, "3.000.047"));

        // 0644 (SN74HC164 multi-line row-major MultiVariant subrows).
        let page_0644 = "\
7.9 Timing Requirements, TA = –55°C to 125°C
SN54HC164 SN74HC164 PARAMETER VCC UNIT
MIN NOM MAX MIN NOM MAX
2 V 4.2 4.2
fclock Clock frequency 4.5 V 21 21 MHz
6 V 25 25";
        let mut r_0644_25 = row(
            "Frequency",
            "maximum_limit",
            "25 MHz",
            "Clock frequency",
            9,
            "fclock Clock frequency 4.5 V 21 21 MHz 6 V 25 25",
        );
        r_0644_25.kind = "limit".into();
        assert!(cited(&r_0644_25, page_0644, "SN74HC164DR"));

        let mut r_0644_21 = r_0644_25.clone();
        r_0644_21.value = "21 MHz".into();
        assert!(cited(&r_0644_21, page_0644, "SN74HC164DR"));

        // Negative control: `VariantA VariantB` (`multi_diff`) has no condition cues -> strictly refused!
        let multi_diff = "\
VariantA VariantB
MIN TYP MAX MIN TYP MAX UNIT
Quiescent current 2 5 mA";
        let mut iq_diff = row(
            "Quiescent current",
            "typical",
            "2 mA",
            "Quiescent current",
            5,
            "Quiescent current 2 5 mA",
        );
        iq_diff.kind = "typical".into();
        assert!(
            !cited(&iq_diff, multi_diff, "EXR-1980"),
            "VariantA VariantB (multi_diff) must remain strictly refused"
        );
    }

    #[test]
    fn h1_class4_diodes_two_group_tables_and_wrong_variant_refusals() {
        // Slash-shorthand and slash-list `matches_mpn` checks.
        assert!(matches_mpn("B240/A", "B240"));
        assert!(matches_mpn("B240/A", "B240-13-F"));
        assert!(matches_mpn("B240/A", "B240A"));
        assert!(matches_mpn("B240/A", "B240A-13-F"));
        assert!(!matches_mpn("B240/A", "B240B-13-F"));
        assert!(!matches_mpn("B240/A", "B2400-13-F"));
        assert!(!matches_mpn("B250/A", "B240A-13-F"));
        assert!(matches_mpn("B520C/B530C/B540C", "B540C-13-F-N"));
        assert!(!matches_mpn("B550C/B560C", "B540C-13-F-N"));

        // 2788 (B240A-13-F): exact stacked Diodes Electrical Characteristics table.
        let page_2788 = "\
Electrical Characteristics (@TA = +25°C, unless otherwise specified.)

Characteristic Symbol Min Typ Max Unit Test Condition
Forward Voltage Drop B220/A, B230/A, B240/A
B250/A, B260/A VF — — 0.50
0.70 V IF = 2.0A, TA = +25°C";
        let mut r_2788_ok = row(
            "Forward voltage",
            "maximum_limit",
            "0.50 V",
            "Forward Voltage Drop",
            2,
            "Forward Voltage Drop B220/A, B230/A, B240/A B250/A, B260/A VF — — 0.50 0.70 V IF = 2.0A, TA = +25°C",
        );
        r_2788_ok.kind = "limit".into();
        r_2788_ok.conditions = vec!["IF = 2.0A".into(), "TA = +25°C".into()];
        assert!(
            cited(&r_2788_ok, page_2788, "B240A-13-F"),
            "2788: 0.50 V must pass for B240A-13-F"
        );

        // Negative control: wrong-variant `0.70 V` for B240A-13-F must stay strictly refused!
        let mut r_2788_bad = r_2788_ok.clone();
        r_2788_bad.value = "0.70 V".into();
        assert!(
            !cited(&r_2788_bad, page_2788, "B240A-13-F"),
            "2788: wrong-variant 0.70 V must be refused for B240A-13-F"
        );
        assert!(
            cited(&r_2788_bad, page_2788, "B260A-13-F"),
            "2788: 0.70 V must pass for B260A-13-F"
        );
        assert!(
            !cited(&r_2788_ok, page_2788, "B260A-13-F"),
            "2788: 0.50 V must be refused for B260A-13-F"
        );

        // 2788 interleaved variant-group layout.
        let page_2788_inline = "\
Characteristic Symbol Min Typ Max Unit
Forward Voltage Drop B220/A, B230/A, B240/A 0.50 V B250/A, B260/A 0.70 V";
        let mut r_2788_il = row(
            "Forward voltage",
            "maximum_limit",
            "0.50 V",
            "Forward Voltage Drop",
            2,
            "Forward Voltage Drop B220/A, B230/A, B240/A 0.50 V B250/A, B260/A 0.70 V",
        );
        r_2788_il.kind = "limit".into();
        assert!(cited(&r_2788_il, page_2788_inline, "B240A-13-F"));
        let mut r_2788_il_bad = r_2788_il.clone();
        r_2788_il_bad.value = "0.70 V".into();
        assert!(!cited(&r_2788_il_bad, page_2788_inline, "B240A-13-F"));

        // 2788 comma-chained 2-group column header layout.
        let page_2788_hdr = "\
B220/A, B230/A, B240/A B250/A, B260/A
Min Typ Max Min Typ Max Unit
Forward Voltage Drop VF — — 0.50 — — 0.70 V";
        let mut r_2788_hdr = row(
            "Forward voltage",
            "maximum_limit",
            "0.50 V",
            "Forward Voltage Drop",
            2,
            "Forward Voltage Drop VF — — 0.50 — — 0.70 V",
        );
        r_2788_hdr.kind = "limit".into();
        assert!(cited(&r_2788_hdr, page_2788_hdr, "B240A-13-F"));
        let mut r_2788_hdr_bad = r_2788_hdr.clone();
        r_2788_hdr_bad.value = "0.70 V".into();
        assert!(!cited(&r_2788_hdr_bad, page_2788_hdr, "B240A-13-F"));

        // 1387 (B540C-13-F-N): exact stacked 2-col Diodes table (Typ + Max for 2 groups).
        let page_1387 = "\
Electrical Characteristics (@TA = +25°C, unless otherwise specified.)

Characteristic Symbol Min Typ Max Unit Test Condition
Forward Voltage Drop B520C, B530C, B540C
B550C, B560C VF —
—
0.475
0.575
0.55
0.70 V IF = 5.0A, TA = +25°C";
        let mut r_1387_ok = row(
            "Forward voltage",
            "maximum_limit",
            "0.55 V",
            "Forward Voltage Drop",
            2,
            "Forward Voltage Drop B520C, B530C, B540C B550C, B560C VF — — 0.475 0.575 0.55 0.70 V IF = 5.0A, TA = +25°C",
        );
        r_1387_ok.kind = "limit".into();
        r_1387_ok.conditions = vec!["IF = 5.0A".into(), "TA = +25°C".into()];
        assert!(
            cited(&r_1387_ok, page_1387, "B540C-13-F-N"),
            "1387: 0.55 V max must pass for B540C-13-F-N"
        );

        let mut r_1387_typ = r_1387_ok.clone();
        r_1387_typ.meaning = "typical".into();
        r_1387_typ.kind = "typical".into();
        r_1387_typ.value = "0.475 V".into();
        assert!(cited(&r_1387_typ, page_1387, "B540C-13-F-N"));

        // Negative controls for 1387: wrong variant (0.70 V) and wrong column (0.475 V as max) refused!
        let mut r_1387_bad_var = r_1387_ok.clone();
        r_1387_bad_var.value = "0.70 V".into();
        assert!(!cited(&r_1387_bad_var, page_1387, "B540C-13-F-N"));
        let mut r_1387_bad_col = r_1387_ok.clone();
        r_1387_bad_col.value = "0.475 V".into();
        assert!(!cited(&r_1387_bad_col, page_1387, "B540C-13-F-N"));
    }

    #[test]
    fn h1_class5_sn54_sn74_shared_ta25_prefix_column_and_refusals() {
        // 1323 (SN74HC688DWR): exact TI Electrical Characteristics header with leading TA = 25°C.
        let page_1323 = "\
5.4 Electrical Characteristics
over recommended operating free-air temperature range (unless otherwise noted)
PARAMETER TEST CONDITIONS VCC
TA = 25°C SN54HC688 SN74HC688
UNIT
MIN TYP MAX MIN MAX MIN MAX

ICC VI = VCC or 0, IO = 0 6 V 8 160 80 µA";
        let mut r_1323_ok = row(
            "Quiescent current",
            "maximum_limit",
            "80 µA",
            "ICC",
            5,
            "ICC VI = VCC or 0, IO = 0 6 V 8 160 80 µA",
        );
        r_1323_ok.kind = "limit".into();
        r_1323_ok.conditions = vec!["VI = VCC or 0".into(), "IO = 0".into(), "6 V".into()];
        assert!(
            cited(&r_1323_ok, page_1323, "SN74HC688DWR"),
            "1323: 80 µA must pass for SN74HC688DWR"
        );

        // Negative controls: SN54HC688 column (160 µA) and unconditioned TA=25°C column (8 µA) refused!
        let mut r_1323_sn54 = r_1323_ok.clone();
        r_1323_sn54.value = "160 µA".into();
        assert!(
            !cited(&r_1323_sn54, page_1323, "SN74HC688DWR"),
            "1323: 160 µA (SN54HC688) must be refused for SN74HC688DWR"
        );
        assert!(
            cited(&r_1323_sn54, page_1323, "SN54HC688J"),
            "1323: 160 µA must pass for SN54HC688J"
        );
        assert!(
            !cited(&r_1323_ok, page_1323, "SN54HC688J"),
            "1323: 80 µA (SN74HC688) must be refused for SN54HC688J"
        );

        let mut r_1323_25c_uncond = r_1323_ok.clone();
        r_1323_25c_uncond.value = "8 µA".into();
        assert!(
            !cited(&r_1323_25c_uncond, page_1323, "SN74HC688DWR"),
            "1323: 8 µA without TA = 25 °C condition must be refused"
        );

        // `8 µA` is accepted ONLY when `TA = 25 °C` is explicitly in `conditions`.
        let lines_1323: Vec<&str> = page_1323.lines().collect();
        let layout_1323 = detect_column_layout(&lines_1323, 7, "SN74HC688DWR");
        assert_eq!(
            layout_1323.variants,
            VariantColumns::MultiVariant {
                total: 3,
                target: 2,
                shared_prefix_groups: 1,
            }
        );
        let cond_25c = vec!["TA = 25 °C".to_string(), "6 V".to_string()];
        let ctx_25c = ColumnCheckCtx {
            quote_slice: "ICC VI = VCC or 0, IO = 0 6 V 8 160 80 µA",
            quote_start: 0,
            line_starts: &[(0, 7)],
            layout: layout_1323,
            conditions: &cond_25c,
            inline_variants: None,
        };
        assert!(single_value_column_ok(
            "8 µA",
            "maximum_limit",
            "limit",
            &ctx_25c
        ));
        assert!(!single_value_column_ok(
            "160 µA",
            "maximum_limit",
            "limit",
            &ctx_25c
        ));

        // Uneven 4-entry row `[typ, max, sn54, sn74]` under `TA = 25°C | SN54HC688 | SN74HC688`.
        let page_1323_uneven = "\
TA = 25°C SN54HC688 SN74HC688
UNIT
MIN TYP MAX MIN MAX MIN MAX

ICC VI = VCC or 0, IO = 0 6 V 2 8 160 80 µA";
        let mut r_uneven_ok = row(
            "Quiescent current",
            "maximum_limit",
            "80 µA",
            "ICC",
            5,
            "ICC VI = VCC or 0, IO = 0 6 V 2 8 160 80 µA",
        );
        r_uneven_ok.kind = "limit".into();
        r_uneven_ok.conditions = vec!["VI = VCC or 0".into(), "IO = 0".into(), "6 V".into()];
        assert!(cited(&r_uneven_ok, page_1323_uneven, "SN74HC688DWR"));

        let mut r_uneven_sn54 = r_uneven_ok.clone();
        r_uneven_sn54.value = "160 µA".into();
        assert!(!cited(&r_uneven_sn54, page_1323_uneven, "SN74HC688DWR"));
        assert!(cited(&r_uneven_sn54, page_1323_uneven, "SN54HC688J"));
        assert!(!cited(&r_uneven_ok, page_1323_uneven, "SN54HC688J"));
    }

    #[test]
    fn v038_rc2_blocker3_all_four_regression_patterns_and_negative_controls() {
        // Pattern 1: 7 TI SN74HCT* parts with footnote `(2)` attached to `SN54HCT*(2)`
        // and blank NOM cells on the 4-number `TA` temperature row.
        let page_sn74hct74 = "\
5.2 Recommended Operating Conditions
over operating free-air temperature range (unless otherwise noted)(1)
SN54HCT74(2) SN74HCT74
UNIT
MIN NOM MAX MIN NOM MAX
VCC Supply voltage 4.5 5 5.5 4.5 5 5.5 V
VIH High-level input voltage Vcc = 4.5 V to 5.5 V 2 2 V
TA Operating free-air temperature −55 125 −40 85 °C";
        let mut r_hct74_ta = row(
            "Operating temperature",
            "minimum_rating",
            "−40 to 85 °C",
            "Operating free-air temperature",
            4,
            "TA Operating free-air temperature −55 125 −40 85 °C",
        );
        r_hct74_ta.kind = "operating_range".into();
        assert!(
            cited(&r_hct74_ta, page_sn74hct74, "SN74HCT74DR"),
            "SN74HCT74DR TA (-40 to 85 °C) must pass with SN54HCT74(2) header footnote"
        );
        // Wrong variant: SN54 range (-55 to 125 °C) must be refused for SN74HCT74DR!
        let mut r_hct74_wrong = r_hct74_ta.clone();
        r_hct74_wrong.value = "-55 to 125 °C".into();
        assert!(
            !cited(&r_hct74_wrong, page_sn74hct74, "SN74HCT74DR"),
            "SN54HCT74 range must stay refused for SN74HCT74DR"
        );
        assert!(cited(&r_hct74_wrong, page_sn74hct74, "SN54HCT74J"));
        assert!(!cited(&r_hct74_ta, page_sn74hct74, "SN54HCT74J"));

        // 9749@r2 variant: `SN54HCT273(2) SN74HCT273` with `–40 125 –40 85 °C`.
        let page_sn74hct273 = "\
5.2 Recommended Operating Conditions
over recommended operating free-air temperature range (unless otherwise noted)(1)
SN54HCT273(2) SN74HCT273
UNIT
MIN NOM MAX MIN NOM MAX
VCC Supply voltage 4.5 5 5.5 4.5 5 5.5 V
TA Operating free-air temperature –40 125 –40 85 °C";
        let mut r_hct273_ta = row(
            "Operating temperature",
            "minimum_rating",
            "-40 to 85 °C",
            "TA Operating free-air temperature",
            4,
            "TA Operating free-air temperature –40 125 –40 85 °C",
        );
        r_hct273_ta.kind = "operating_range".into();
        assert!(cited(&r_hct273_ta, page_sn74hct273, "SN74HCT273PWR"));
        let mut r_hct273_wrong = r_hct273_ta.clone();
        r_hct273_wrong.value = "-40 to 125 °C".into();
        assert!(!cited(&r_hct273_wrong, page_sn74hct273, "SN74HCT273PWR"));

        // Pattern 2: 2 TI LM386 parts (`0112@r2`, `9516@orig`) with shorthand `-3,`
        // inside a single comma-separated variant list (`LM386N-1, -3, LM386M-1, LM386MM-1`).
        let page_lm386 = "\
6.5 Electrical Characteristics
over operating free-air temperature range (unless otherwise noted)
PARAMETER TEST CONDITIONS MIN TYP MAX UNIT

VS Operating Supply Voltage
LM386N-1, -3, LM386M-1, LM386MM-1 4 12
V
LM386N-4 5 18";
        let mut r_lm386 = row(
            "Supply voltage",
            "minimum_rating",
            "4–12 V",
            "VS Operating Supply Voltage",
            5,
            "VS Operating Supply Voltage LM386N-1, -3, LM386M-1, LM386MM-1 4 12 V",
        );
        r_lm386.kind = "operating_range".into();
        r_lm386.conditions = vec!["LM386N-1, -3, LM386M-1, LM386MM-1".into()];
        assert!(
            cited(&r_lm386, page_lm386, "LM386N-1/NOPB"),
            "0112@r2 LM386N-1/NOPB 4–12 V must pass"
        );
        assert!(
            cited(&r_lm386, page_lm386, "LM386MX-1/NOPB"),
            "9516@orig LM386MX-1/NOPB 4–12 V must pass"
        );
        let mut r_lm386_wrong = r_lm386.clone();
        r_lm386_wrong.conditions.clear();
        assert!(
            !cited(&r_lm386_wrong, page_lm386, "LM386N-4/NOPB"),
            "competing LM386N-4 must not match unconditioned LM386N-1/M-1/MM-1 row"
        );

        // Pattern 3: 2 TI SN74LS00 parts (`0085@orig`, `9511@orig`) with `, and `
        // joining one shared variant list (`SN5400, SN54LS00, and SN74LS00 –0.4 mA`).
        let page_sn74ls00 = "\
6.3 Recommended Operating Conditions
over operating free-air temperature range (unless otherwise noted)
MIN NOM MAX UNIT

IOH High-level output current
SN5400, SN54LS00, and SN74LS00 –0.4
mA
SNx4S00 –1";
        let mut r_ls00 = row(
            "Output current",
            "minimum_rating",
            "-0.4 mA",
            "IOH High-level output current",
            4,
            "IOH High-level output current SN5400, SN54LS00, and SN74LS00 –0.4 mA",
        );
        r_ls00.kind = "capability".into();
        r_ls00.conditions = vec![
            "High-level output current".into(),
            "SN5400, SN54LS00, and SN74LS00".into(),
        ];
        assert!(
            cited(&r_ls00, page_sn74ls00, "SN74LS00DR"),
            "0085@orig SN74LS00DR IOH -0.4 mA must pass"
        );
        assert!(
            cited(&r_ls00, page_sn74ls00, "SN74LS00DBR"),
            "9511@orig SN74LS00DBR IOH -0.4 mA must pass"
        );
        let mut r_ls00_wrong = r_ls00.clone();
        r_ls00_wrong.conditions.clear();
        assert!(
            !cited(&r_ls00_wrong, page_sn74ls00, "SN74S00DR"),
            "competing SN74S00DR must not match unconditioned SN5400/SN54LS00/SN74LS00 row"
        );

        // Pattern 4: 1 ST LM339DT part (`0219@r5`) with vertically stacked part numbers
        // sharing one single-line temperature range cell (`LM339DT\nLM339ADT\n0 °C, +70 °C`).
        let page_lm339 = "\
7 Ordering information
Table 7. Order codes

Part number Temperature
range Package Packing Marking

LM139DT
LM139ADT
-55 °C, +125 °C
SO14

LM339DT
LM339ADT
0 °C, +70 °C

SO14 339";
        let mut r_lm339 = row(
            "Operating temperature",
            "minimum_rating",
            "0 °C to +70 °C",
            "LM339DT",
            17,
            "LM339DT LM339ADT 0 °C, +70 °C",
        );
        r_lm339.kind = "operating_range".into();
        r_lm339.conditions = vec!["LM339DT LM339ADT".into()];
        assert!(
            cited(&r_lm339, page_lm339, "LM339DT"),
            "0219@r5 LM339DT 0 °C to +70 °C must pass"
        );
        // Competing LM139DT row must stay refused for LM339DT!
        let mut r_lm339_wrong = row(
            "Operating temperature",
            "minimum_rating",
            "-55 °C to +125 °C",
            "LM139DT",
            17,
            "LM139DT LM139ADT -55 °C, +125 °C",
        );
        r_lm339_wrong.kind = "operating_range".into();
        assert!(!cited(&r_lm339_wrong, page_lm339, "LM339DT"));
    }

    #[test]
    fn v038_rc2_blocker4_1323_0644_and_h1_candidates_with_strict_negatives() {
        // 1. 1323@orig (SN74HC688DWR, p. 5) exact hayro layout: `VCC` is a standalone
        //    column header on line 2, while row prints `6 V 8 160 80 μA` and conditions
        //    declare `VCC = 6 V`.
        let page_1323_exact = "\
5.4 Electrical Characteristics
over recommended operating free-air temperature range (unless otherwise noted)
PARAMETER TEST CONDITIONS VCC
TA = 25°C SN54HC688 SN74HC688
UNIT
MIN TYP MAX MIN MAX MIN MAX

ICC VI = VCC or 0, IO = 0 6 V 8 160 80 μA";
        let mut r_1323 = row(
            "Quiescent current",
            "maximum_limit",
            "80 μA",
            "ICC",
            5,
            "ICC VI = VCC or 0, IO = 0 6 V 8 160 80 μA",
        );
        r_1323.kind = "limit".into();
        r_1323.conditions = vec!["VI = VCC or 0".into(), "IO = 0".into(), "VCC = 6 V".into()];
        assert!(
            cited(&r_1323, page_1323_exact, "SN74HC688DWR"),
            "1323@orig exact hayro p. 5 (80 μA with VCC = 6 V) must pass"
        );
        // Negative controls for 1323@orig:
        // - wrong column (SN54's 160 μA) must stay refused
        let mut r_1323_sn54 = r_1323.clone();
        r_1323_sn54.value = "160 μA".into();
        assert!(!cited(&r_1323_sn54, page_1323_exact, "SN74HC688DWR"));
        // - fabricated condition value (`VCC = 3.3 V`) must stay refused
        let mut r_1323_bad_vcc = r_1323.clone();
        r_1323_bad_vcc.conditions = vec![
            "VI = VCC or 0".into(),
            "IO = 0".into(),
            "VCC = 3.3 V".into(),
        ];
        assert!(!cited(&r_1323_bad_vcc, page_1323_exact, "SN74HC688DWR"));
        // - non-column header symbol (`TA = 6 V`, where `TA = 25°C` is an assignment) must stay refused
        let mut r_1323_bad_sym = r_1323.clone();
        r_1323_bad_sym.conditions =
            vec!["VI = VCC or 0".into(), "IO = 0".into(), "TA = 6 V".into()];
        assert!(!cited(&r_1323_bad_sym, page_1323_exact, "SN74HC688DWR"));
        // - cannot steal `6 V` from a different inline assignment (`VI = 6 V`)
        let page_1323_bound = "\
PARAMETER TEST CONDITIONS VCC
TA = 25°C SN54HC688 SN74HC688
UNIT
MIN TYP MAX MIN MAX MIN MAX

ICC VI = 6 V, IO = 0 8 160 80 μA";
        let mut r_1323_steal = row(
            "Quiescent current",
            "maximum_limit",
            "80 μA",
            "ICC",
            5,
            "ICC VI = 6 V, IO = 0 8 160 80 μA",
        );
        r_1323_steal.kind = "limit".into();
        r_1323_steal.conditions = vec!["IO = 0".into(), "VCC = 6 V".into()];
        assert!(!cited(&r_1323_steal, page_1323_bound, "SN74HC688DWR"));

        // 2. 0644@orig (SN74HC164DR, p. 9) exact hayro split super-header:
        //    `SN54HC164` on line 5, `PARAMETER VCC SN74HC164 UNIT` on line 6.
        let page_0644_exact = "\
7.9 Timing Requirements, TA = –55°C to 125°C
over recommended operating free-air temperature range (unless otherwise noted)
RECOMMENDED
SN54HC164
PARAMETER VCC SN74HC164 UNIT
MIN NOM MAX MIN NOM MAX
2 V 4.2 4.2
fclock Clock frequency 4.5 V 21 21 MHz
6 V 25 25
CLR low 4.5 V 30 25 ns";
        let mut r_0644 = row(
            "Frequency",
            "maximum_limit",
            "25 MHz",
            "fclock Clock frequency",
            9,
            "fclock Clock frequency 4.5 V 21 21 MHz 6 V 25 25",
        );
        r_0644.kind = "limit".into();
        r_0644.conditions = vec!["6 V".into()];
        assert!(
            cited(&r_0644, page_0644_exact, "SN74HC164DR"),
            "0644@orig exact hayro p. 9 split super-header (25 MHz) must pass"
        );
        // Wrong variant on split super-header: SN54HC164 value `30` on `30 25` must be refused for SN74HC164DR!
        let mut r_0644_bad_var = row(
            "Frequency",
            "maximum_limit",
            "30 ns",
            "CLR low",
            9,
            "CLR low 4.5 V 30 25 ns",
        );
        r_0644_bad_var.kind = "limit".into();
        assert!(!cited(&r_0644_bad_var, page_0644_exact, "SN74HC164DR"));

        // 3. Remaining H1 candidates sharing principled root causes:
        //    - 0840@r1 & 2916@orig: `Pin 1 to pin 2` pin index must not pollute voltage columns!
        let page_0840 = "\
Table 10. ESDA25P35-1U1M Electrical characteristics (Tamb = 25 °C, unless otherwise specified)

Symbol Parameter definition Test condition Min. Typ. Max. Unit
VRM Reverse Stand-Off voltage Pin 1 to pin 2 22.0 V";
        let mut r_0840 = row(
            "Rated voltage",
            "minimum_rating",
            "22.0 V",
            "Reverse Stand-Off voltage",
            6,
            "VRM Reverse Stand-Off voltage Pin 1 to pin 2 22.0 V",
        );
        r_0840.kind = "capability".into();
        r_0840.conditions = vec!["Pin 1 to pin 2".into()];
        assert!(cited(&r_0840, page_0840, "ESDA25P35-1U1M"));

        let page_2916 = "\
Table 3. ESDA7P60-1U1M Electrical characteristics (Tamb = 25 °C, unless otherwise specified)

Symbol Parameter definition Test condition Min. Typ. Max. Unit
VRM Reverse Stand-Off voltage Pin 1 to pin 2 5.0 V";
        let mut r_2916 = row(
            "Rated voltage",
            "minimum_rating",
            "5.0 V",
            "Reverse Stand-Off voltage",
            3,
            "Reverse Stand-Off voltage Pin 1 to pin 2 5.0 V",
        );
        r_2916.kind = "capability".into();
        r_2916.conditions = vec!["Pin 1 to pin 2".into()];
        assert!(cited(&r_2916, page_2916, "ESDA7P60-1U1M"));

        //    - 1472@orig: conditioned multi-subrow under `MIN NOM MAX UNIT` must not pair
        //      subrow 1 (`4`) and subrow 2 (`8`) as `[Min, Max]`, while refusing wrong subrow (`4`).
        let page_1472 = "\
5.3 Recommended Operating Conditions
MIN NOM MAX UNIT

IOL Low-level output current
VCC = 2 V 50 µA
VCC = 3.3 V ± 0.3 V 4
mA
VCC = 5 V ± 0.5 V 8";
        let mut r_1472 = row(
            "Output current",
            "minimum_rating",
            "8 mA",
            "Low-level output current",
            5,
            "IOL Low-level output current VCC = 2 V 50 µA VCC = 3.3 V ± 0.3 V 4 mA VCC = 5 V ± 0.5 V 8",
        );
        r_1472.kind = "capability".into();
        r_1472.conditions = vec![
            "Low-level output current".into(),
            "VCC = 5 V ± 0.5 V".into(),
        ];
        assert!(cited(&r_1472, page_1472, "SN74AHC595DR"));
        let mut r_1472_wrong_subrow = r_1472.clone();
        r_1472_wrong_subrow.value = "4 mA".into();
        assert!(!cited(&r_1472_wrong_subrow, page_1472, "SN74AHC595DR"));

        // 4. Wrong-column negative controls `0009@r2` and `0680@r1` stay 100% strictly refused!
        let page_0009_real = "Symbol Min Typ Max Units\nVSD 0.7 1 V";
        assert!(!cited(
            &row(
                "Forward voltage",
                "maximum_limit",
                "0.7 V",
                "VSD",
                2,
                "VSD 0.7 1 V"
            ),
            page_0009_real,
            "AO3400A",
        ));
        let page_0680_real = "\
Symbol Parameter Test Conditions Min. Typ. Max. Units
VGS(th) Gate Threshold Voltage VDS = VGS, ID = 250uA 0.45 - 1.2 V";
        let mut r_0680_bad = row(
            "Gate threshold voltage (VGS(th))",
            "maximum_limit",
            "0.45 V",
            "Gate Threshold Voltage",
            4,
            "VGS(th) Gate Threshold Voltage VDS = VGS, ID = 250uA 0.45 - 1.2 V",
        );
        r_0680_bad.conditions = vec!["VDS = VGS".into(), "ID = 250uA".into()];
        assert!(!cited(&r_0680_bad, page_0680_real, "FS8205"));
    }

    #[test]
    fn v038_rc3_slash_family_parenthetical_variants_and_pin_x_to_y_indices() {
        // 1. Slash/shorthand variant lists (`0084@orig` CH340G/K/T/R/B, `1705@orig` ATtiny25V/45V/85V).
        let page_ch340 = "Parameter Min Typ Max Unit\nCH340G/K/T/R/B 0.09 0.2 mA";
        let mut r_ch340_max = row(
            "Quiescent current",
            "maximum_limit",
            "0.2 mA",
            "CH340G/K/T/R/B",
            8,
            "CH340G/K/T/R/B 0.09 0.2 mA",
        );
        r_ch340_max.kind = "limit".into();
        r_ch340_max.conditions = vec!["CH340G/K/T/R/B".into()];
        assert!(cited(&r_ch340_max, page_ch340, "CH340G"));
        let mut r_ch340_typ = r_ch340_max.clone();
        r_ch340_typ.meaning = "typical".into();
        r_ch340_typ.kind = "typical".into();
        r_ch340_typ.value = "0.09 mA".into();
        assert!(cited(&r_ch340_typ, page_ch340, "CH340G"));

        let page_attiny = "Operating Voltage\n– 1.8 - 5.5V for ATtiny25V/45V/85V";
        let mut r_attiny = row(
            "Supply voltage",
            "minimum_rating",
            "1.8 - 5.5V",
            "Operating Voltage",
            1,
            "Operating Voltage – 1.8 - 5.5V for ATtiny25V/45V/85V",
        );
        r_attiny.kind = "operating_range".into();
        r_attiny.conditions = vec!["ATtiny25V/45V/85V".into()];
        assert!(cited(&r_attiny, page_attiny, "ATTINY85V-10SU"));

        // 2. Family/grade/suffix/parenthetical variants (`0611` CD54 and 74HC, `0502` TLV1117C,
        //    `1910` LM2902-N, `0041` B3F-G parenthetical, `9638` LM35D).
        let page_cd74 = "MIN MAX UNIT\nCD54 and 74HC types 2 6 V";
        let mut r_cd74 = row(
            "Supply voltage",
            "minimum_rating",
            "2 to 6 V",
            "CD54 and 74HC types",
            6,
            "CD54 and 74HC types 2 6 V",
        );
        r_cd74.kind = "operating_range".into();
        r_cd74.conditions = vec!["CD54 and 74HC types".into()];
        assert!(cited(&r_cd74, page_cd74, "CD74HC4067SM96"));

        let page_tlv = "MIN NOM MAX UNIT\nTJ (2) Junction temperature\nTLV1117C 0 125\n°C";
        let mut r_tlv = row(
            "Operating temperature",
            "minimum_rating",
            "0–125 °C",
            "Junction temperature",
            5,
            "TJ (2) Junction temperature TLV1117C 0 125 °C",
        );
        r_tlv.kind = "operating_range".into();
        r_tlv.conditions = vec!["TLV1117C".into()];
        assert!(cited(&r_tlv, page_tlv, "TLV1117-33CDCYR"));

        let page_lm2902 = "MIN MAX UNIT\nSupply Voltage (V+ - V-): LM2902-N 3 26 V";
        let mut r_lm2902 = row(
            "Supply voltage",
            "minimum_rating",
            "3–26 V",
            "Supply Voltage",
            4,
            "Supply Voltage (V+ - V-): LM2902-N 3 26 V",
        );
        r_lm2902.kind = "operating_range".into();
        r_lm2902.conditions = vec!["LM2902-N".into()];
        assert!(cited(&r_lm2902, page_lm2902, "LM2902MX/NOPB"));

        let page_b3f =
            "Rating (resistive load) 1 to 50 mA, 3 to 24 VDC (B3F-G: 100 μA to 50 mA, 3 to 24 VDC)";
        let mut r_b3f = row(
            "Rated current",
            "minimum_rating",
            "50 mA",
            "Rating (resistive load)",
            2,
            page_b3f,
        );
        r_b3f.kind = "capability".into();
        r_b3f.conditions = vec!["3 to 24 VDC".into(), "resistive load".into()];
        assert!(cited(&r_b3f, page_b3f, "B3F-1000"));

        let page_lm35 = "\
MIN MAX UNIT
Specified operating temperature: TMIN to
TMAX

LM35, LM35A –55 150
LM35C, LM35CA –40 110 °C
LM35D 0 100";
        let mut r_lm35 = row(
            "Operating temperature",
            "minimum_rating",
            "0–100 °C",
            "LM35D",
            4,
            "Specified operating temperature: TMIN to TMAX LM35, LM35A –55 150 LM35C, LM35CA –40 110 °C LM35D 0 100",
        );
        r_lm35.kind = "operating_range".into();
        r_lm35.conditions = vec!["LM35D".into()];
        assert!(cited(&r_lm35, page_lm35, "LM35DMX/NOPB"));

        // 3. `Pin X to Y` pin-index filtering (`0722@r2`, `2589@orig`, `2747@r2`).
        let page_0722 = "\
PARAMETER TEST CONDITIONS MIN TYP MAX UNIT
VRWM Reverse stand-off voltage Pin 1 to 2 or Pin 2 to 1 5.5 V";
        let mut r_0722 = row(
            "Rated voltage",
            "minimum_rating",
            "5.5 V",
            "Reverse stand-off voltage",
            5,
            "VRWM Reverse stand-off voltage Pin 1 to 2 or Pin 2 to 1 5.5 V",
        );
        r_0722.kind = "capability".into();
        r_0722.conditions = vec!["Pin 1 to 2 or Pin 2 to 1".into()];
        assert!(cited(&r_0722, page_0722, "TPD1E10B06DPYR"));
        assert!(cited(&r_0722, page_0722, "TPD1E10B06DYAR"));

        let page_2747 = "\
Parameter Symbol Conditions Min Typ Max Unit
Reverse Stand-Off Voltage V M RW Pin 5 to 2 5 V";
        let mut r_2747 = row(
            "Rated voltage",
            "minimum_rating",
            "5 V",
            "Reverse Stand-Off Voltage",
            2,
            "Reverse Stand-Off Voltage V M RW Pin 5 to 2 5 V",
        );
        r_2747.kind = "capability".into();
        r_2747.conditions = vec!["Pin 5 to 2".into()];
        assert!(cited(&r_2747, page_2747, "SRV05-4.TCT"));
    }
}
