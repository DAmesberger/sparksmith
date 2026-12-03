//! The person gives the package's values: after the generator kept
//! refusing those read off the drawing, an editable table of the last
//! values the model gave, with the generator's refusal beside them. Each
//! committed cell is checked against the generator's rules (a dry run of
//! `library.generate_part`), and its words come back into the same item;
//! Make makes the package with the person's values.
use crate::{Phase, Request, State, ask, json, stated_page};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{Evidence, Source, Waits, limits};

/// The layout of the values item (`data/items/values.json`).
pub const VALUES_LAYOUT: &str = "values";
/// Its actions.
pub const MAKE: &str = "make";
pub const LEAVE: &str = "leave";

/// Nanometres per millimetre: the generators' unit.
const NM: i64 = 1_000_000;

/// `nm` as millimetres, as few digits as it needs (`450000` → `0.45`).
pub fn mm(nm: i64) -> String {
    let sign = if nm < 0 { "-" } else { "" };
    let nm = nm.unsigned_abs();
    let whole = nm / NM.unsigned_abs();
    let part = nm % NM.unsigned_abs();
    if part == 0 {
        return format!("{sign}{whole}");
    }
    let digits = format!("{part:06}");
    format!("{sign}{whole}.{}", digits.trim_end_matches('0'))
}

/// Millimetres as text (`0.45`, `2`, `-0.1`) in nanometres; None when it
/// is not a number or has more than six decimals.
pub fn nm(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() && part.is_empty() || part.len() > 6 {
        return None;
    }
    if !whole
        .chars()
        .chain(part.chars())
        .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut digits = String::from(part);
    while digits.len() < 6 {
        digits.push('0');
    }
    let part: i64 = digits.parse().ok()?;
    let value = whole.checked_mul(NM)?.checked_add(part)?;
    Some(if negative { -value } else { value })
}

/// A parameter that counts rather than measures: shown as it is.
fn counted(name: &str) -> bool {
    name.ends_with("count") || name.ends_with("pins") || name.ends_with("rows")
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Row<'a> {
    param: &'a str,
    value: String,
    unit: &'static str,
    state: &'static str,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Data<'a> {
    title: String,
    summary: String,
    rows: Vec<Row<'a>>,
    source: Evidence,
}

/// The item's data: each value, the generator's words on them, and the
/// drawing's page.
fn data(state: &State) -> String {
    let refused = !state.values_check.is_empty();
    json(&Data {
        title: crate::pins::cut(format!(
            "Values of the package {} of {}",
            state.code, state.part
        )),
        summary: crate::pins::cut(if refused {
            format!(
                "The generator {} refuses them: {}",
                state.generator, state.values_check
            )
        } else {
            format!("The generator {} accepts these values.", state.generator)
        }),
        rows: state
            .person_params
            .iter()
            .map(|(name, value)| Row {
                param: name,
                value: if counted(name) {
                    value.to_string()
                } else {
                    mm(*value)
                },
                unit: if counted(name) { "" } else { "mm" },
                state: if refused { "check" } else { "ok" },
            })
            .collect(),
        source: Evidence {
            source: Source::Document,
            reference: state.pages.document.clone(),
            page: stated_page(&state.pages),
            location: "drawing".into(),
            quote: state.code.clone(),
        },
    })
}

/// The values item, shown first or again with new data under its id.
pub fn item(state: &State, id: u32) -> Request {
    Request::Item {
        id,
        layout: VALUES_LAYOUT.into(),
        data: data(state),
        waits: Waits::Open,
        place: crate::PLACE_CHAT.into(),
    }
}

/// The model's last values, read from its answer: shown to the person.
pub fn read(state: &mut State, view: &str) -> Vec<Request> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Params {
        #[serde(rename = "/params", default)]
        params: BTreeMap<String, i64>,
    }
    let read: Params = codec::read(view.as_bytes(), limits::EVENT_BYTES).unwrap_or_default();
    // The values the plugin converted from the model's, in nanometres;
    // else whatever whole numbers the answer holds.
    let converted: BTreeMap<String, i64> = state
        .read_params
        .iter()
        .filter_map(|(key, value)| match value {
            crate::lengths::Param::Whole(n) => Some((key.clone(), *n)),
            _ => None,
        })
        .collect();
    state.person_params = if converted.is_empty() {
        read.params
    } else {
        converted
    };
    // The refusal that brought the person here, beside the values.
    state.values_check = state.note.clone();
    let requests = ask(state, "values-edit", Phase::Asking);
    state.values_item = state.open.last().map_or(0, |o| o.id);
    requests
}

/// A cell's value as the item answers it: an integer, or a decimal as
/// text.
struct Cellular(String);

impl<'de> Deserialize<'de> for Cellular {
    fn deserialize<D: sparksmith_generator_sdk::step::serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Seen;
        impl sparksmith_generator_sdk::step::serde::de::Visitor<'_> for Seen {
            type Value = Cellular;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a number, as text or a whole number")
            }
            fn visit_str<E>(self, v: &str) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

#[derive(Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Cell {
    row: String,
    column: String,
    value: Cellular,
}

#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Changed {
    #[serde(default)]
    cells: Vec<Cell>,
}

/// Something the person did in the values item: a changed value is
/// checked against the generator's rules; Make makes the package with the
/// values; Leave leaves it unmade.
pub fn input(state: &mut State, action: &str, values: &str) -> Vec<Request> {
    match action {
        MAKE => ask(state, "make", Phase::Making),
        LEAVE => crate::unmade(state),
        _ => {
            let changed: Changed =
                codec::read(values.as_bytes(), limits::EVENT_BYTES).unwrap_or_default();
            for cell in changed.cells.iter().filter(|c| c.column == "value") {
                let value = if counted(&cell.row) {
                    cell.value.0.trim().parse().ok()
                } else {
                    nm(&cell.value.0)
                };
                if let (Some(value), Some(held)) = (value, state.person_params.get_mut(&cell.row)) {
                    *held = value;
                }
            }
            ask(state, "values-check", Phase::Asking)
        }
    }
}

/// The generator's words on the values (none: it takes them), shown in
/// the same item.
pub fn checked(state: &mut State, refusal: Option<&str>) -> Vec<Request> {
    state.values_check = refusal.unwrap_or_default().to_string();
    alloc::vec![item(state, state.values_item)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millimetres_read_and_write_without_floats() {
        assert_eq!(mm(450_000), "0.45");
        assert_eq!(mm(2_000_000), "2");
        assert_eq!(mm(-100_000), "-0.1");
        assert_eq!(mm(1), "0.000001");
        assert_eq!(nm("0.45"), Some(450_000));
        assert_eq!(nm("2"), Some(2_000_000));
        assert_eq!(nm(".5"), Some(500_000));
        assert_eq!(nm("-0.1"), Some(-100_000));
        assert_eq!(nm("0.0000001"), None);
        assert_eq!(nm("abc"), None);
        assert_eq!(nm(""), None);
    }
}
