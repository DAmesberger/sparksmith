//! What a plugin sees of a reply (`docs/decision-engine.md`, "The wire",
//! rule 2): canonical JSON text, integers and text only, the parts the
//! request asked for, cut to what an event carries.
use serde_json::{Map, Value};
use sparksmith_generator_abi::codec;

/// `value` with every number that is not an integer as text in its
/// shortest decimal form (`1.68`), so no float reaches a module. A float
/// that is a whole number in range becomes that integer. Every text (and
/// key) is in Unicode NFC, which the wire carries only: a datasheet page
/// printing an ohm sign (U+2126) reads as the Greek capital omega.
pub fn canonical(value: &Value) -> Value {
    use unicode_normalization::{UnicodeNormalization, is_nfc};
    let nfc = |text: &str| -> String {
        if is_nfc(text) {
            text.to_owned()
        } else {
            text.nfc().collect()
        }
    };
    match value {
        Value::String(text) => Value::String(nfc(text)),
        Value::Number(n) if n.is_i64() || n.is_u64() => value.clone(),
        Value::Number(n) => match n.as_f64() {
            // Whole and exactly representable: the integer it is.
            Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                // Display writes a whole float without a fraction or an
                // exponent, so the text is the integer's.
                format!("{f}")
                    .parse::<i64>()
                    .map_or_else(|_| Value::String(format!("{f}")), Value::from)
            }
            // Display is the shortest text that reads back as the same
            // float, never with an exponent.
            Some(f) => Value::String(format!("{f}")),
            None => Value::String(n.to_string()),
        },
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (nfc(key), canonical(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The canonical JSON text of `value` (sorted keys, no spaces), after
/// [`canonical`].
pub fn text(value: &Value) -> Result<String, String> {
    let bytes = codec::encode(&canonical(value)).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// The bytes `text` takes inside an event, where it is carried as a
/// string, its quotes and backslashes escaped: a view or an answer is held
/// to the event's bound by this, not by its own length.
pub fn carried(text: &str) -> Result<usize, String> {
    Ok(codec::encode(&Value::String(text.to_owned()))
        .map_err(|e| e.to_string())?
        .len())
}

/// Read canonical or plain JSON text a plugin sent (a command's
/// parameters, an item's data, a result): integers and text only.
pub fn parse(text: &str, limit: usize) -> Result<Value, String> {
    if text.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    codec::read(text.as_bytes(), limit).map_err(|e| e.to_string())
}

fn size(value: &Value) -> usize {
    text(value).map_or(usize::MAX, |t| t.len())
}

/// Halve the largest list of `value`, or else its longest text; whether
/// anything was left to cut.
fn cut_once(value: &mut Value) -> bool {
    fn largest_list<'a>(value: &'a mut Value, best: &mut Option<(usize, &'a mut Vec<Value>)>) {
        match value {
            Value::Array(items) => {
                let weight: usize = items.iter().map(size).fold(0, usize::saturating_add);
                if items.len() > 1 && best.as_ref().is_none_or(|(w, _)| weight > *w) {
                    *best = Some((weight, items));
                } else {
                    for item in items {
                        largest_list(item, best);
                    }
                }
            }
            Value::Object(map) => {
                for (_, item) in map.iter_mut() {
                    largest_list(item, best);
                }
            }
            _ => {}
        }
    }
    fn longest_text<'a>(value: &'a mut Value, best: &mut Option<&'a mut String>) {
        match value {
            Value::String(s) => {
                if s.len() > 64 && best.as_ref().is_none_or(|b| s.len() > b.len()) {
                    *best = Some(s);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|i| longest_text(i, best)),
            Value::Object(map) => map.iter_mut().for_each(|(_, i)| longest_text(i, best)),
            _ => {}
        }
    }
    let mut list = None;
    largest_list(value, &mut list);
    if let Some((_, items)) = list {
        let keep = items.len().div_ceil(2).min(items.len() - 1);
        items.truncate(keep);
        return true;
    }
    let mut longest = None;
    longest_text(value, &mut longest);
    if let Some(s) = longest {
        let mut keep = s.len() / 2;
        while !s.is_char_boundary(keep) {
            keep -= 1;
        }
        s.truncate(keep);
        return true;
    }
    false
}

/// What `segments` of a pointer read in `value`. A `*` segment reads
/// every element of a list and gives the list of what the rest reads in
/// each (an element in which it reads nothing is left out).
fn walk(value: &Value, segments: &[&str]) -> Option<Value> {
    let Some((segment, rest)) = segments.split_first() else {
        return Some(value.clone());
    };
    if *segment == "*" {
        return match value {
            Value::Array(items) => Some(Value::Array(
                items.iter().filter_map(|item| walk(item, rest)).collect(),
            )),
            _ => None,
        };
    }
    let key = segment.replace("~1", "/").replace("~0", "~");
    let next = match value {
        Value::Object(map) => map.get(&key),
        Value::Array(items) => key.parse::<usize>().ok().and_then(|n| items.get(n)),
        _ => None,
    }?;
    walk(next, rest)
}

/// What `pointer` reads in `value`: a JSON pointer, in which a `*`
/// segment stands for every element of a list (`/rows/*/name` is the
/// list of the rows' names).
pub fn read(value: &Value, pointer: &str) -> Option<Value> {
    match pointer.strip_prefix('/') {
        None if pointer.is_empty() => Some(value.clone()),
        None => None,
        Some(rest) => walk(value, &rest.split('/').collect::<Vec<_>>()),
    }
}

/// The view of `value` a request's `want` names: an object from each
/// pointer to what it reads there ([`read`]; a pointer that reads nothing
/// is left out), as canonical text of at most `limit` bytes. A view that would
/// pass the limit is cut, lists keeping their first items, and the second
/// answer says so. No pointers: the empty text.
pub fn view(value: &Value, want: &[String], limit: usize) -> Result<(String, bool), String> {
    if want.is_empty() {
        return Ok((String::new(), false));
    }
    let mut out = Map::new();
    for pointer in want {
        if let Some(found) = read(value, pointer) {
            out.insert(pointer.clone(), canonical(&found));
        }
    }
    let mut out = Value::Object(out);
    let mut cut = false;
    loop {
        let written = text(&out)?;
        if carried(&written)? <= limit {
            return Ok((written, cut));
        }
        if !cut_once(&mut out) {
            // Nothing left to shorten: the pointers alone pass the limit.
            return Ok(("{}".into(), true));
        }
        cut = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The live ESP32-S31 run failed reading its marking page: page 66
    /// prints an ohm sign (U+2126), and the view of the page's text could
    /// not be written ("a text value is not in Unicode normal form C"), so
    /// the run ended failed. Every view is NFC: the omega it stands for.
    #[test]
    fn a_view_of_text_not_in_nfc_is_given_in_nfc() -> Result<(), String> {
        let page = json!({"text": "\u{2022} 50 \u{2126} impedance", "\u{2126}": 1});
        let (seen, cut) = view(&page, &["/text".into(), "/\u{2126}".into()], 4096)?;
        assert!(!cut);
        assert!(seen.contains("50 \u{03A9} impedance"), "{seen}");
        assert!(!seen.contains('\u{2126}'), "{seen}");
        Ok(())
    }

    /// A view is held to the bound as an event carries it, a string with
    /// its quotes escaped: JSON text full of quotes takes more than its own
    /// length, and a view that fits only unescaped is cut.
    #[test]
    fn a_view_is_measured_as_the_event_carries_it() -> Result<(), String> {
        let rows: Vec<Value> = (0..40).map(|n| json!({"a": n, "b": "x"})).collect();
        let value = json!({ "rows": rows });
        let plain = text(&canonical(&value))?;
        assert!(carried(&plain)? > plain.len());
        let (seen, cut) = view(&value, &["/rows".into()], plain.len() + 20)?;
        assert!(cut, "fits unescaped only, so it is cut");
        assert!(carried(&seen)? <= plain.len() + 20);
        Ok(())
    }

    #[test]
    fn a_number_that_is_not_an_integer_is_text_in_its_shortest_decimal_form() -> Result<(), String>
    {
        let reply: Value = serde_json::from_str(
            r#"{"pad": 1.68, "pitch": 0.5, "count": 16, "small": 0.0000001, "whole": 2.0,
                "list": [1.70, -0.25], "none": null, "ok": true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(
            text(&reply)?,
            r#"{"count":16,"list":["1.7","-0.25"],"none":null,"ok":true,"pad":"1.68","pitch":"0.5","small":"0.0000001","whole":2}"#
        );
        // What a plugin sent reads back, and a float in it is refused.
        assert_eq!(parse(r#"{"pages":"3"}"#, 100)?, json!({"pages": "3"}));
        assert!(parse(r#"{"x":1.5}"#, 100).is_err());
        assert_eq!(parse("", 100)?, json!({}));
        Ok(())
    }

    #[test]
    fn a_view_is_what_each_pointer_reads_and_is_cut_to_fit() -> Result<(), String> {
        let reply = json!({"findings": [{"code": "a"}, {"code": "b"}], "accepted": false,
            "plan": {"rows": 99}});
        let (seen, cut) = view(
            &reply,
            &["/accepted".into(), "/plan/rows".into(), "/absent".into()],
            1000,
        )?;
        assert_eq!(seen, r#"{"/accepted":false,"/plan/rows":99}"#);
        assert!(!cut);
        assert_eq!(view(&reply, &[], 1000)?, (String::new(), false));
        // The whole reply, by the empty pointer.
        let (whole, _) = view(&reply, &[String::new()], 1000)?;
        assert!(whole.starts_with(r#"{"":{"accepted":false"#), "{whole}");

        // Too large for an event: the list keeps its first items.
        let rows: Vec<Value> = (0..400)
            .map(|n| json!({"number": n, "name": format!("IO{n}")}))
            .collect();
        let (seen, cut) = view(&json!({"rows": rows}), &["/rows".into()], 2000)?;
        assert!(cut && seen.len() <= 2000, "{}", seen.len());
        let back: Value = serde_json::from_str(&seen).map_err(|e| e.to_string())?;
        let kept = back["/rows"].as_array().map_or(0, Vec::len);
        assert!(kept > 10 && kept < 400, "{kept}");
        assert_eq!(back["/rows"][0]["name"], "IO0");
        // A star reads every element of a list: the names alone, and the
        // lists inside lists.
        let listed = json!({"shipped": [
            {"name": "tabbed", "description": {"presets": [
                {"key": "sot-23-6", "aliases": ["SOT-23-6", "SC-74"]},
                {"key": "sot-223", "aliases": ["SOT-223"]}]}},
            {"name": "broken"},
            {"name": "chip", "description": {"presets": [{"key": "0603", "aliases": ["0603"]}]}}]});
        let (seen, cut) = view(
            &listed,
            &[
                "/shipped/*/name".into(),
                "/shipped/*/description/presets/*/aliases".into(),
                "/shipped/2/description/presets/*/key".into(),
                "/shipped/*/absent".into(),
                "/name/*".into(),
            ],
            1000,
        )?;
        assert!(!cut);
        assert_eq!(
            seen,
            r#"{"/shipped/*/absent":[],"/shipped/*/description/presets/*/aliases":[[["SOT-23-6","SC-74"],["SOT-223"]],[["0603"]]],"/shipped/*/name":["tabbed","broken","chip"],"/shipped/2/description/presets/*/key":["0603"]}"#
        );
        // One long text is shortened where there is no list.
        let (seen, cut) = view(&json!({"text": "é".repeat(4000)}), &["/text".into()], 500)?;
        assert!(cut && seen.len() <= 500);
        Ok(())
    }
}
