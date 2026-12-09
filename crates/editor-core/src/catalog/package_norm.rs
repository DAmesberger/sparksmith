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
    let query_compact = compact(&folded);
    let mut push_unique = |candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    for group in &ontology.package_aliases {
        let canonical = fold(&group.canonical);
        let group_matches = canonical == folded
            || compact(&canonical) == query_compact
            || group.aliases.iter().any(|alias| {
                let af = fold(alias);
                af == folded || compact(&af) == query_compact
            });
        if group_matches {
            push_unique(canonical);
            for alias in &group.aliases {
                push_unique(fold(alias));
            }
        }
    }

    // Package family expansion: e.g. `vqfn-16` <-> `qfn-16`/`wqfn-16`, or
    // `sot-23` -> `sot-23-5`/`sot25`/`tsot-23-5`/`sc-74a`/`dbv`.
    let (prefix, pins) = split_family_pins(&folded);
    for family in &ontology.package_families {
        let matched_full = family
            .iter()
            .any(|f| fold(f) == folded || compact(f) == query_compact);
        let matched_prefix = !matched_full
            && family
                .iter()
                .any(|f| fold(f) == prefix || compact(f) == compact(prefix));
        if matched_full || matched_prefix {
            for member in family {
                let mf = fold(member);
                if matched_prefix
                    && let Some(pins) = pins
                {
                    push_unique(format!("{mf}-{pins}"));
                    push_unique(format!("{mf}{pins}"));
                } else {
                    push_unique(mf);
                }
            }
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

/// Whether a single package label `pkg_label` matches an alias `needle`,
/// preventing imperial chip code `"0603"` from falsely matching `"0603 metric"`
/// (which is imperial 0201).
fn label_matches_alias(pkg_folded: &str, pkg_compact: &str, needle: &str) -> bool {
    if is_plain_chip_digits(needle) {
        // Strip metric spelling (`0603 metric`, `0603m`) before matching a plain
        // imperial code so imperial 0603 never hits 0201 (0603 metric).
        let metric_phrase = format!("{needle} metric");
        let metric_short = format!("{needle}m");
        let scrubbed = pkg_folded
            .replace(&metric_phrase, "")
            .replace(&metric_short, "");
        return super::words::starts_word(&scrubbed, needle);
    }
    if pkg_folded.contains(needle) || super::words::starts_word(pkg_folded, needle) {
        return true;
    }
    let needle_compact = compact(needle);
    needle_compact.len() >= 3 && pkg_compact.contains(&needle_compact)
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
