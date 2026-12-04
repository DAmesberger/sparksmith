//! A pinout's rows against a package's terminals, by number: the core of
//! `library.compare_pins` (decision engine §7.1 step 2, "count and complete
//! numbering against the package's terminals"). Numbers compare as printed
//! text, trimmed: `01` is not `1`, so a leading zero the package does not
//! have is told as a missing and an extra number.
use super::PinNumbers;
use crate::library::PackageDefinition;
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// The lines of words an answer gives at most; the lists stay whole.
pub const MAX_WORDS: usize = 64;

/// One number and the rows that give it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct NumberedRows {
    pub number: String,
    pub rows: Vec<String>,
    /// For a duplicated number: the rows' names, in the order of `rows`, where given
    /// (empty otherwise): two names for one number is a conflict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

/// The rows of one variant against a package's terminals.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct NumbersCompared {
    /// Every terminal numbered once, and no other number.
    pub ok: bool,
    /// The variant compared.
    pub variant: String,
    /// Rows that number a pin in the variant.
    pub rows: usize,
    /// Numbers those rows give (a row on several pads gives several).
    pub numbers: usize,
    /// The package's terminals.
    pub terminals: usize,
    /// Package terminals no row numbers, in the package's order.
    pub missing: Vec<String>,
    /// Numbers rows give that the package has no terminal for.
    pub extra: Vec<NumberedRows>,
    /// Numbers given more than once, with every row giving them.
    pub duplicated: Vec<NumberedRows>,
    /// Rows that give no number in the variant.
    pub unnumbered: Vec<String>,
    /// A missing terminal and an extra number that differ only in leading
    /// zeros or letter case (`01` and `1`, `a1` and `A1`): likely the same
    /// pin, for a person to confirm. Both stay in `missing` and `extra`;
    /// nothing is merged.
    pub likely: Vec<LikelyPair>,
    /// The answer for a person, one line per finding, at most
    /// [`MAX_WORDS`].
    pub words: Vec<String>,
}

/// A missing terminal and the extra number that may be it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LikelyPair {
    /// The package's designation.
    pub terminal: String,
    /// The number as the rows print it.
    pub number: String,
    pub rows: Vec<String>,
}

/// `number` with letters folded to lower case and each run of digits
/// without its leading zeros (`A01` → `a1`, `00` → `0`).
fn loose(number: &str) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if !digits.is_empty() {
            let trimmed = digits.trim_start_matches('0');
            out.push_str(if trimmed.is_empty() { "0" } else { trimmed });
            digits.clear();
        }
    };
    for c in number.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.extend(c.to_lowercase());
        }
    }
    flush(&mut digits, &mut out);
    out
}

fn rows_words(rows: &[String]) -> String {
    let quoted: Vec<String> = rows.iter().map(|r| format!("‘{r}’")).collect();
    match quoted.as_slice() {
        [one] => format!("row {one}"),
        _ => format!("rows {}", quoted.join(", ")),
    }
}

/// `rows` (each row's key and its numbers in `variant`, `None` when it
/// gives none) against the terminals of `package`.
pub fn compare<'a>(
    variant: &str,
    rows: impl IntoIterator<Item = (&'a str, Option<&'a PinNumbers>)>,
    package: &PackageDefinition,
) -> NumbersCompared {
    compare_named(
        variant,
        rows.into_iter().map(|(row, list)| (row, list, "")),
        package,
    )
}

/// The same, each row with its name, so that a number two rows give is
/// told with both names (a conflict when they differ).
pub fn compare_named<'a>(
    variant: &str,
    rows: impl IntoIterator<Item = (&'a str, Option<&'a PinNumbers>, &'a str)>,
    package: &PackageDefinition,
) -> NumbersCompared {
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let mut given: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut unnumbered = Vec::new();
    let mut numbered_rows = 0usize;
    let mut numbers = 0usize;
    for (row, list, name) in rows {
        if !name.is_empty() {
            names.insert(row.to_owned(), name.to_owned());
        }
        let Some(list) = list.filter(|l| !l.is_empty()) else {
            unnumbered.push(row.to_owned());
            continue;
        };
        numbered_rows += 1;
        for number in list.iter() {
            numbers += 1;
            let number = number.trim().to_owned();
            let entry = given.entry(number.clone()).or_default();
            if entry.is_empty() {
                order.push(number);
            }
            entry.push(row.to_owned());
        }
    }
    let designations: BTreeSet<&str> = package
        .terminals
        .iter()
        .map(|t| t.designation.trim())
        .collect();
    let missing: Vec<String> = package
        .terminals
        .iter()
        .map(|t| t.designation.trim())
        .filter(|d| !given.contains_key(*d))
        .map(str::to_owned)
        .collect();
    let with_rows = |number: &String| {
        let rows = given.get(number).cloned().unwrap_or_default();
        let named: Vec<String> = rows
            .iter()
            .map(|r| names.get(r).cloned().unwrap_or_default())
            .collect();
        NumberedRows {
            number: number.clone(),
            names: if named.iter().all(String::is_empty) {
                Vec::new()
            } else {
                named
            },
            rows,
        }
    };
    let extra: Vec<NumberedRows> = order
        .iter()
        .filter(|n| !designations.contains(n.as_str()))
        .map(with_rows)
        // Names tell two rows apart on one number: a duplicate's only.
        .map(|mut extra| {
            extra.names.clear();
            extra
        })
        .collect();
    let duplicated: Vec<NumberedRows> = order
        .iter()
        .filter(|n| given.get(*n).is_some_and(|r| r.len() > 1))
        .map(with_rows)
        .collect();
    let likely: Vec<LikelyPair> = missing
        .iter()
        .flat_map(|terminal| {
            let key = loose(terminal);
            extra
                .iter()
                .filter(move |e| loose(&e.number) == key)
                .map(|e| LikelyPair {
                    terminal: terminal.clone(),
                    number: e.number.clone(),
                    rows: e.rows.clone(),
                })
        })
        .collect();
    let mut words = Vec::new();
    for pair in &likely {
        words.push(format!(
            "Number {} ({}) may be terminal {}: they differ only in leading zeros or case.",
            pair.number,
            rows_words(&pair.rows),
            pair.terminal
        ));
    }
    for number in &missing {
        words.push(format!(
            "Terminal {number} of the package has no row in {variant}."
        ));
    }
    for e in &extra {
        words.push(format!(
            "Number {} ({}) is not a terminal of the package.",
            e.number,
            rows_words(&e.rows)
        ));
    }
    for d in &duplicated {
        let named = if d.names.is_empty() {
            String::new()
        } else {
            format!(" ({})", d.names.join(", "))
        };
        words.push(format!(
            "Number {} is given {} times: {}{named}.",
            d.number,
            d.rows.len(),
            rows_words(&d.rows)
        ));
    }
    for row in &unnumbered {
        words.push(format!("Row ‘{row}’ gives no number in {variant}."));
    }
    let terminals = package.terminals.len();
    // No terminals and no numbers compare nothing: never a match.
    let empty = terminals == 0 && numbers == 0;
    if empty {
        words.push(
            "The package has no terminals and the rows give no numbers: nothing is compared."
                .to_owned(),
        );
    } else if words.is_empty() {
        words.push(format!(
            "{numbered_rows} rows number all {terminals} terminals of the package once each."
        ));
    } else if numbers != terminals {
        words.insert(
            0,
            format!("The rows give {numbers} numbers; the package has {terminals} terminals."),
        );
    }
    if words.len() > MAX_WORDS {
        let more = words.len() - (MAX_WORDS - 1);
        words.truncate(MAX_WORDS - 1);
        words.push(format!("And {more} more; the lists hold every one."));
    }
    NumbersCompared {
        ok: !empty
            && missing.is_empty()
            && extra.is_empty()
            && duplicated.is_empty()
            && unnumbered.is_empty(),
        variant: variant.to_owned(),
        rows: numbered_rows,
        numbers,
        terminals,
        missing,
        extra,
        duplicated,
        unnumbered,
        likely,
        words,
    }
}
