//! How a word of a search names text, the one rule every part search
//! follows (the catalog's index, the generators' presets): a word matches
//! where a word of the text starts, never inside one ("fuse" does not find
//! "Littelfuse"), and a word also means the words the search vocabulary
//! gives it (`generic-families.json`'s `synonyms`: "button" also asks for
//! "tactile"). The vocabulary is library data; nothing here names a word.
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

/// `word` (lower case) and every word the search vocabulary says it also
/// means, `word` first; just `word` without the shipped standards.
pub fn meanings(word: &str) -> Vec<String> {
    let mut out = vec![word.to_owned()];
    if let Some(spaced) = attached_unit_spaced(word) {
        out.push(spaced);
    }
    if let Ok(standards) = standards::get() {
        for synonym in &standards.generic.synonyms {
            if synonym.word.eq_ignore_ascii_case(word) {
                out.extend(synonym.means.iter().map(|m| m.to_lowercase()));
            }
        }
    }
    out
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
}
