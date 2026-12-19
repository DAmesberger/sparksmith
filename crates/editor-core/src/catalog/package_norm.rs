//! Package alias, family, and physical body-dimension normalization for catalog
//! search. All alias tables live in the shipped search ontology
//! (`library/catalog/search-ontology.json`); nothing here hardcodes library data.
use super::query::{BODY_TOLERANCE_MM, fold};
use super::shape::PackageShape;
use crate::library::standards;

/// Strip spaces, hyphens, underscores and dots for compact package comparison
/// (`"SOT-23-5"` -> `"sot235"`, `"DO-214AC"` -> `"do214ac"`).
pub fn compact(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether `code` is a plain imperial chip code (`0201`, `0402`, `0603`, `0805`, `1206`, ...).
fn is_plain_chip_digits(text: &str) -> bool {
    (4..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

/// Split an optional trailing pin count suffix from a package name
/// (`"vqfn-16"` -> `("vqfn", Some("16"))`, `"qfn24"` -> `("qfn", Some("24"))`).
fn split_family_pins(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim();
    if let Some((head, tail)) = trimmed.rsplit_once('-')
        && !head.is_empty()
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return (head, Some(tail));
    }
    let digit_start = trimmed
        .bytes()
        .rposition(|b| !b.is_ascii_digit())
        .map_or(0, |i| i + 1);
    if digit_start > 0 && digit_start < trimmed.len() {
        let (head, tail) = trimmed.split_at(digit_start);
        if head.bytes().all(|b| b.is_ascii_alphabetic()) {
            return (head, Some(tail));
        }
    }
    (trimmed, None)
}

/// If `folded` ends with `<digit>l` (standard JEDEC/vendor N-lead suffix such
/// as `"sot23-6l"`, `"soic-8l"`, `"qfn-56l"`), return the stem without the
/// trailing `'l'` (`"sot23-6"`, `"soic-8"`, `"qfn-56"`).
fn strip_lead_count_suffix(folded: &str) -> Option<&str> {
    let stem = folded.strip_suffix('l')?;
    let last = stem.bytes().last()?;
    if stem.len() >= 2 && last.is_ascii_digit() && stem.bytes().any(|b| b.is_ascii_alphabetic()) {
        Some(stem)
    } else {
        None
    }
}

/// All normalized folded aliases equivalent to `query_pkg` (including `query_pkg`
/// itself first), derived from the shipped `SearchOntology`.
pub fn aliases_of(query_pkg: &str) -> Vec<String> {
    let folded = fold(query_pkg.trim());
    let mut out = vec![folded.clone()];
    if folded.is_empty() {
        return out;
    }
    let Ok(standards) = standards::get() else {
        return out;
    };
    let ontology = &standards.search_ontology;
    let push_unique = |out: &mut Vec<String>, candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    let expand_one = |out: &mut Vec<String>, needle: &str| -> bool {
        let needle_compact = compact(needle);
        let mut matched_alias = false;
        for group in &ontology.package_aliases {
            let canonical = fold(&group.canonical);
            let group_matches = canonical == needle
                || compact(&canonical) == needle_compact
                || group.aliases.iter().any(|alias| {
                    let af = fold(alias);
                    af == needle || compact(&af) == needle_compact
                });
            if group_matches {
                matched_alias = true;
                push_unique(out, canonical);
                for alias in &group.aliases {
                    push_unique(out, fold(alias));
                }
            }
        }

        // Package family expansion: e.g. `vqfn-16` <-> `qfn-16`/`wqfn-16`, or
        // `sot-23` -> `sot-23-5`/`sot25`/`tsot-23-5`/`sc-74a`/`dbv`.
        let (prefix, pins) = split_family_pins(needle);
        for family in &ontology.package_families {
            let matched_full = family
                .iter()
                .any(|f| fold(f) == needle || compact(f) == needle_compact);
            let matched_prefix = !matched_full
                && family
                    .iter()
                    .any(|f| fold(f) == prefix || compact(f) == compact(prefix));
            if matched_full || matched_prefix {
                for member in family {
                    let mf = fold(member);
                    if matched_prefix && let Some(pins) = pins {
                        push_unique(out, format!("{mf}-{pins}"));
                        push_unique(out, format!("{mf}{pins}"));
                    } else {
                        push_unique(out, mf);
                    }
                }
            }
        }
        matched_alias
    };

    let direct_alias = expand_one(&mut out, &folded);
    if !direct_alias && let Some(stem) = strip_lead_count_suffix(&folded) {
        push_unique(&mut out, stem.to_owned());
        expand_one(&mut out, stem);
    }

    out
}

/// Whether `token` looks like a standard JEDEC/vendor package code with an
/// alphabetic family prefix followed by digits (e.g. `DIP-18`, `SOT-666`,
/// `PLCC-4`, `PLCC4`, `LGA-8`, `QFN-56`, `SOIC-16`, `TSSOP-24`, `SC-89`).
fn looks_like_package_code(token: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "htssop", "tssop", "vssop", "ssop", "msop", "qsop", "tsot", "soic", "pdip", "plcc",
        "lqfp", "tqfp", "pqfp", "hqfp", "vqfn", "wqfn", "uqfn", "hqfn", "tqfn", "vdfn", "wdfn",
        "udfn", "fbga", "lfbga", "tfbga", "vfbga", "ufbga", "wlcsp", "dip", "dil", "sot", "sod",
        "sop", "qfn", "dfn", "qfp", "bga", "lga", "son", "csp", "mlf", "sip", "zip", "so", "to",
        "sc", "do",
    ];
    let folded = fold(token);
    for prefix in PREFIXES {
        let Some(rest) = folded.strip_prefix(prefix) else {
            continue;
        };
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        if rest.is_empty() || !rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            continue;
        }
        // Require only digits/hyphens, plus an optional trailing variant letter
        // (`SOT23-6L`, `SOIC-16N`, `TO-236AB`).
        let trimmed = rest.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let suffix_len = rest.len().saturating_sub(trimmed.len());
        if suffix_len <= 2
            && !trimmed.is_empty()
            && !trimmed.ends_with('-')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-')
        {
            return true;
        }
    }
    false
}

/// Extract conventional package codes from free-text package descriptions
/// (e.g. `"SOT-223"`, `"DIP-18"`, `"QFN-56"`, `"SOT25"`, `"SOT-23-5"`,
/// `"SO-8"`, `"PLCC-4"`), ignoring plain prose words and bare numbers.
pub(crate) fn extract_codes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        let tok = raw.trim_matches('-');
        if tok.len() < 3 || tok.len() > 24 || !tok.bytes().any(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
        let recognized = if has_digit {
            is_known_package(tok) || looks_like_package_code(tok)
        } else {
            // Non-digit codes only when explicitly listed in the ontology
            // (`SMA`, `SMB`, `SMC`, `DPAK`, `D2PAK`, etc.).
            is_known_package(tok)
        };
        if recognized && !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(tok)) {
            out.push(tok.to_owned());
        }
    }
    out
}

/// Whether `query_pkg` is recognized by the shipped package alias or family tables.
pub fn is_known_package(query_pkg: &str) -> bool {
    let folded = fold(query_pkg.trim());
    if folded.is_empty() {
        return false;
    }
    let Ok(standards) = standards::get() else {
        return false;
    };
    let ontology = &standards.search_ontology;
    let query_compact = compact(&folded);
    let (prefix, _) = split_family_pins(&folded);
    let prefix_compact = compact(prefix);
    ontology.package_aliases.iter().any(|group| {
        let c = fold(&group.canonical);
        c == folded
            || compact(&c) == query_compact
            || group.aliases.iter().any(|a| {
                let af = fold(a);
                af == folded || compact(&af) == query_compact
            })
    }) || ontology.package_families.iter().any(|family| {
        family.iter().any(|f| {
            let ff = fold(f);
            let fc = compact(&ff);
            ff == folded || fc == query_compact || ff == prefix || fc == prefix_compact
        })
    })
}

/// Expected `[length, width]` in mm for `query_pkg` when the ontology declares it.
pub fn body_mm_of(query_pkg: &str) -> Option<[f64; 2]> {
    let folded = fold(query_pkg.trim());
    let query_compact = compact(&folded);
    let standards = standards::get().ok()?;
    for group in &standards.search_ontology.package_aliases {
        let Some([l_um, w_um]) = group.body_um else {
            continue;
        };
        let canonical = fold(&group.canonical);
        let matched = canonical == folded
            || compact(&canonical) == query_compact
            || group.aliases.iter().any(|alias| {
                let af = fold(alias);
                af == folded || compact(&af) == query_compact
            });
        if matched {
            return Some([f64::from(l_um) / 1000.0, f64::from(w_um) / 1000.0]);
        }
    }
    None
}

/// Whether `needle` appears in `hay` starting and ending on token boundaries:
/// never mid-word (`"sop-16"` / `"sop16"` must not match `"tssop-16"`,
/// `"ssop-16"`, `"msop-8"`, or `"htssop-16"`), and never mid-number (`"soic-1"`
/// must not match `"soic-16"`).
fn matches_bounded(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needle_first_digit = needle.chars().next().is_some_and(char::is_numeric);
    let needle_last_alpha = needle.chars().last().is_some_and(char::is_alphabetic);
    let needle_last_digit = needle.chars().last().is_some_and(char::is_numeric);
    let mut previous: Option<char> = None;
    for (at, c) in hay.char_indices() {
        let start_ok = match previous {
            None => true,
            Some(p) => {
                !p.is_alphanumeric() || (needle_first_digit && p.is_alphabetic() && c.is_numeric())
            }
        };
        if start_ok && hay[at..].starts_with(needle) {
            let after = hay[at + needle.len()..].chars().next();
            let end_ok = match after {
                None => true,
                Some(n) => {
                    !n.is_alphanumeric()
                        || (needle_last_alpha && n.is_numeric())
                        || (needle_last_digit && n.is_alphabetic())
                }
            };
            if end_ok {
                return true;
            }
        }
        previous = Some(c);
    }
    false
}

/// Whether `pkg_folded` contains a separator-delimited token (or full compact
/// form) matching `needle_compact` starting at the token's beginning and ending
/// on a boundary (never matching a suffix like `"sop16"` inside `"tssop16"`).
fn matches_compact_token(pkg_folded: &str, pkg_compact: &str, needle_compact: &str) -> bool {
    if needle_compact.len() < 3 {
        return false;
    }
    if pkg_compact == needle_compact {
        return true;
    }
    let needle_last_alpha = needle_compact
        .chars()
        .last()
        .is_some_and(char::is_alphabetic);
    let needle_last_digit = needle_compact.chars().last().is_some_and(char::is_numeric);
    for token in pkg_folded.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_') {
        let tc = compact(token);
        if tc == needle_compact {
            return true;
        }
        if let Some(rest) = tc.strip_prefix(needle_compact)
            && let Some(next) = rest.chars().next()
            && ((needle_last_alpha && next.is_numeric())
                || (needle_last_digit && next.is_alphabetic()))
        {
            return true;
        }
    }
    false
}

/// Whether a single package label `pkg_label` matches an alias `needle`,
/// preventing imperial chip code `"0603"` from falsely matching `"0603 metric"`
/// (which is imperial 0201) and preventing `"sop-16"` from falsely matching
/// `"tssop-16"` / `"ssop-16"` / `"htssop-16"`.
fn label_matches_alias(pkg_folded: &str, pkg_compact: &str, needle: &str) -> bool {
    if is_plain_chip_digits(needle) {
        // Strip metric spelling (`0603 metric`, `0603m`) before matching a plain
        // imperial code so imperial 0603 never hits 0201 (0603 metric).
        let metric_phrase = format!("{needle} metric");
        let metric_short = format!("{needle}m");
        let scrubbed = pkg_folded
            .replace(&metric_phrase, "")
            .replace(&metric_short, "");
        return matches_bounded(&scrubbed, needle);
    }
    if matches_bounded(pkg_folded, needle) {
        return true;
    }
    let needle_compact = compact(needle);
    matches_compact_token(pkg_folded, pkg_compact, &needle_compact)
}

/// Whether an entry's `packages` or `shapes` match `query_pkg` via direct label,
/// ontology alias/family normalization, or `PackageShape` body dimensions.
/// Returns the matched package label (or dimension description) when matched.
pub fn match_entry(
    packages: &[String],
    shapes: &[PackageShape],
    query_pkg: &str,
) -> Option<String> {
    let folded_query = fold(query_pkg.trim());
    if folded_query.is_empty() {
        return None;
    }
    let aliases = aliases_of(&folded_query);
    for pkg in packages {
        let pkg_folded = fold(pkg);
        let pkg_compact = compact(&pkg_folded);
        if aliases
            .iter()
            .any(|alias| label_matches_alias(&pkg_folded, &pkg_compact, alias))
        {
            return Some(pkg.clone());
        }
    }
    if let Some([ql, qw]) = body_mm_of(&folded_query) {
        let near = |a: f64, b: f64| (a - b).abs() <= BODY_TOLERANCE_MM;
        for shape in shapes {
            if let Some([l, w, _]) = shape.body
                && ((near(l, ql) && near(w, qw)) || (near(l, qw) && near(w, ql)))
            {
                return Some(
                    packages
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("{ql}×{qw} mm")),
                );
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tssop_ssop_msop_do_not_match_soic_or_sop_aliases() {
        for (label, needle) in [
            ("tssop-16", "sop-16"),
            ("tssop-16", "sop16"),
            ("tssop16", "sop16"),
            ("ssop-16", "sop-16"),
            ("htssop-16", "sop-16"),
            ("msop-8", "sop-8"),
            ("soic-16", "soic-1"),
            ("0603 metric", "0603"),
        ] {
            let f = fold(label);
            let c = compact(&f);
            assert!(
                !label_matches_alias(&f, &c, needle),
                "expected '{label}' NOT to match '{needle}'"
            );
        }
        for (label, needle) in [
            ("SOIC-16", "soic-16"),
            ("SOIC-16N", "soic-16"),
            ("SOIC-16 (3.9mm)", "soic16"),
            ("SOP-16", "sop-16"),
            ("SOP-16", "sop16"),
            ("QFN-24-EP", "qfn24"),
            ("SOT-23-5", "sot235"),
            ("TSSOP-16", "tssop-16"),
            ("0603", "0603"),
            ("R0603", "0603"),
        ] {
            let f = fold(label);
            let c = compact(&f);
            assert!(
                label_matches_alias(&f, &c, needle),
                "expected '{label}' to match '{needle}'"
            );
        }
    }

    #[test]
    fn lead_count_l_suffix_and_code_extraction() {
        let _context = crate::library::standards::Context::fixture()
            .ok()
            .map(|c| c.enter());

        // `SOT23-6L` matches `SOT-23-6` without matching `SOT-666` or `SOT-23-5`.
        assert!(match_entry(&["SOT-23-6".into()], &[], "SOT23-6L").is_some());
        assert!(match_entry(&["SOT-666".into()], &[], "SOT23-6L").is_none());
        assert!(match_entry(&["SOT-23-5".into()], &[], "SOT23-6L").is_none());
        assert!(match_entry(&["SOT-666".into()], &[], "sot666").is_some());
        assert!(match_entry(&["SOT-23-6".into()], &[], "SOT-666").is_none());

        // Code extraction picks up JEDEC codes from descriptions and ignores prose/bare numbers.
        let extracted = extract_codes(
            "Diodes AP2112K-3.3: 3.3 V, 600 mA LDO in SOT25 (SOT-23-5); also DIP-18, QFN-56, SOT-666, PLCC-4, SO-8.",
        );
        for want in ["SOT25", "SOT-23-5", "DIP-18", "QFN-56", "SOT-666", "PLCC-4", "SO-8"] {
            assert!(
                extracted.iter().any(|c| c.eq_ignore_ascii_case(want)),
                "missing {want} in {extracted:?}"
            );
        }
        for unwanted in ["Diodes", "600", "3.3", "LDO"] {
            assert!(
                !extracted.iter().any(|c| c.eq_ignore_ascii_case(unwanted)),
                "unexpected {unwanted} in {extracted:?}"
            );
        }
    }
}
