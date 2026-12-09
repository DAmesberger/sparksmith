//! How a word of a search names text, the one rule every part search
//! follows (the catalog's index, the generators' presets, shipped parts):
//! a word matches where a word of the text starts, never inside one
//! ("fuse" does not find "Littelfuse"), and a word also means the words the
//! search vocabulary and ontology give it (`catalog/search-ontology.json`
//! and `generic-families.json`'s `synonyms`). The vocabulary is library data;
//! nothing here names a domain word.
use crate::library::standards;

/// Whether `needle` (lower case) starts at a word boundary of `hay`
/// (lower case): at its start, after a character that is not a letter or
/// digit, or where letters turn to digits or digits to letters ("0603" in
/// "r0603", "k7" in "4k7").
pub fn starts_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut previous: Option<char> = None;
    for (at, c) in hay.char_indices() {
        let boundary = match previous {
            None => true,
            Some(p) => {
                !p.is_alphanumeric()
                    || (p.is_alphabetic() && c.is_numeric())
                    || (p.is_numeric() && c.is_alphabetic())
            }
        };
        if boundary && hay[at..].starts_with(needle) {
            return true;
        }
        previous = Some(c);
    }
    false
}

/// Light English plural folding for search tokens: `"resistors"` -> `"resistor"`,
/// `"switches"` -> `"switch"`, `"batteries"` -> `"battery"`, while preserving
/// short tokens, numeric tokens, and electronics acronyms ending in `s` (`tvs`,
/// `nmos`, `pmos`, `cmos`, `smps`, `vds`, `vgs`, `rds`, `bus`, `plus`).
pub fn singularize(word: &str) -> Option<String> {
    if word.len() < 4 || !word.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') {
        return None;
    }
    if word.ends_with("ies") && word.len() >= 5 {
        return Some(format!("{}y", &word[..word.len() - 3]));
    }
    if (word.ends_with("ches") || word.ends_with("shes") || word.ends_with("xes"))
        && word.len() >= 6
    {
        return Some(word[..word.len() - 2].to_owned());
    }
    if let Some(stem) = word.strip_suffix('s') {
        // Keep words ending in double-s, -us, -is, -os (nmos/pmos/cmos), -ps (smps),
        // -ds (vds/rds), -gs (vgs), -vs (tvs).
        if stem.ends_with('s')
            || stem.ends_with('u')
            || stem.ends_with('i')
            || stem.ends_with('o')
            || stem.ends_with("mp")
            || stem.ends_with("vd")
            || stem.ends_with("vg")
            || stem.ends_with("rd")
        {
            return None;
        }
        if stem.len() >= 3 {
            return Some(stem.to_owned());
        }
    }
    None
}

/// Split a trailing unit suffix off a leading numeric token (`"3.3v"` →
/// `"3.3 v"`, `"600ma"` → `"600 ma"`) so attached-unit queries match
/// space-separated descriptions without altering mixed codes like `"4k7"` or
/// `"0603"`.
fn attached_unit_spaced(word: &str) -> Option<String> {
    let bytes = word.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut split = 0;
    let mut seen_dot = false;
    while split < bytes.len() {
        let b = bytes[split];
        if b.is_ascii_digit() {
            split += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            split += 1;
        } else {
            break;
        }
    }
    if split == 0 || split == bytes.len() || bytes[split - 1] == b'.' {
        return None;
    }
    let unit = &word[split..];
    let unit_len = unit.chars().count();
    let valid_unit = (1..=4).contains(&unit_len)
        && unit
            .chars()
            .all(|c| c.is_ascii_alphabetic() || matches!(c, 'µ' | 'μ' | 'Ω' | 'ω'));
    valid_unit.then(|| format!("{} {unit}", &word[..split]))
}

/// One expanded meaning of a search word, recording whether it came from a
/// synonym expansion (which receives a `0.85x` BM25F discount) vs direct/folded form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meaning {
    pub text: String,
    pub is_synonym: bool,
}

/// `word` (lower case) and every expanded meaning from plural folding,
/// attached-unit spacing, `generic-families.json` synonyms, and
/// `search-ontology.json` equivalents/expansions. Direct forms come first
/// (`is_synonym: false`), followed by ontology synonyms (`is_synonym: true`).
pub fn expanded_meanings(word: &str) -> Vec<Meaning> {
    let mut out: Vec<Meaning> = Vec::new();
    let mut push = |text: String, is_synonym: bool| {
        if text.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|m| m.text == text) {
            if !is_synonym {
                existing.is_synonym = false;
            }
        } else {
            out.push(Meaning { text, is_synonym });
        }
    };

    push(word.to_owned(), false);
    if let Some(spaced) = attached_unit_spaced(word) {
        push(spaced, false);
    }
    let singular = singularize(word);
    if let Some(ref s) = singular {
        push(s.clone(), false);
    }

    let lookup_forms: Vec<&str> = std::iter::once(word).chain(singular.as_deref()).collect();

    if let Ok(standards) = standards::get() {
        for form in &lookup_forms {
            for synonym in &standards.generic.synonyms {
                if synonym.word.eq_ignore_ascii_case(form) {
                    for m in &synonym.means {
                        push(m.to_lowercase(), true);
                    }
                }
            }
            for group in &standards.search_ontology.equivalents {
                if group.iter().any(|g| g.eq_ignore_ascii_case(form)) {
                    for g in group {
                        let lower = g.to_lowercase();
                        if !lower.eq_ignore_ascii_case(word) {
                            push(lower, true);
                        }
                    }
                }
            }
            for exp in &standards.search_ontology.expansions {
                if exp.word.eq_ignore_ascii_case(form) {
                    for m in &exp.means {
                        push(m.to_lowercase(), true);
                    }
                }
            }
        }
    }
    out
}

/// `word` (lower case) and every word the search vocabulary says it also
/// means, `word` first; just `word` (plus light plural/unit spacing) without
/// the shipped standards.
pub fn meanings(word: &str) -> Vec<String> {
    expanded_meanings(word)
        .into_iter()
        .map(|m| m.text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_matches_where_a_word_starts() {
        assert!(starts_word("littelfuse mdsm-4", "mdsm"));
        assert!(!starts_word("littelfuse mdsm-4", "fuse"));
        assert!(starts_word("fuse 1206", "fuse"));
        assert!(starts_word("r0603", "0603"));
        assert!(starts_word("4k7", "k7"));
        assert!(starts_word("sma (do-214ac)", "do-214"));
        assert!(!starts_word("tactile", "act"));
    }

    #[test]
    fn attached_number_and_unit_matches_spaced_text() {
        assert_eq!(attached_unit_spaced("3.3v").as_deref(), Some("3.3 v"));
        assert_eq!(attached_unit_spaced("600ma").as_deref(), Some("600 ma"));
        assert_eq!(attached_unit_spaced("100mhz").as_deref(), Some("100 mhz"));
        assert_eq!(attached_unit_spaced("0603"), None);
        assert_eq!(attached_unit_spaced("4k7"), None);
        assert_eq!(attached_unit_spaced("ap2112k"), None);
        assert_eq!(attached_unit_spaced("3."), None);
        let hay = "3.3 v 600 ma ldo regulator, sot25 (diodes ap2112k-3.3)";
        assert!(meanings("3.3v").iter().any(|m| starts_word(hay, m)));
        assert!(meanings("600ma").iter().any(|m| starts_word(hay, m)));
    }

    #[test]
    fn plural_folding_and_ontology_synonyms() {
        let _ctx = crate::library::standards::Context::fixture().map(|c| c.enter());
        assert_eq!(singularize("resistors").as_deref(), Some("resistor"));
        assert_eq!(singularize("capacitors").as_deref(), Some("capacitor"));
        assert_eq!(singularize("switches").as_deref(), Some("switch"));
        assert_eq!(singularize("batteries").as_deref(), Some("battery"));
        assert_eq!(singularize("nmos"), None);
        assert_eq!(singularize("tvs"), None);
        assert_eq!(singularize("smps"), None);

        assert!(meanings("buck").iter().any(|m| m == "step-down"));
        assert!(
            meanings("op-amp")
                .iter()
                .any(|m| m == "operational amplifier")
        );
        assert!(meanings("tvs").iter().any(|m| m == "esd"));
        assert!(meanings("decoupling").iter().any(|m| m == "capacitor"));
        assert!(meanings("nfet").iter().any(|m| m == "n-channel mosfet"));
    }
}
