//! Chat items a plugin declares (`docs/decision-engine.md`, "Items"): a
//! layout of primitives the app draws, bound to the item's data by JSON
//! pointers. A plugin draws nothing: no markup, no colours, no fonts.
//!
//! A layout is a file of the bundle, `data/items/<name>.json`
//! ([`ItemLayout`]). The module asks for an item by the layout's name with
//! the item's data (`sparksmith_generator_abi::step::Request::Item`); the
//! person's answer comes back as one typed [`ItemAnswer`]. The set of
//! primitives ([`Part`]) is closed and generic: the app learns what a
//! table or a page excerpt is, never what a pin table is. A layout naming a
//! primitive this app does not have fails its load check, and its plugin is
//! listed as unavailable with the reason.
//!
//! Conventions of an item's data that the app resolves:
//! - an **evidence** object is `{"source", "reference", "page", "location",
//!   "quote"}` as on the wire; for a document page the app renders the page
//!   and finds the quote on it;
//! - a **handle** is text the host issued (`draft:26`, `blob:…`);
//! - a row's **state** is `ok`, `check` or `open`.
use super::{MAX_TITLE, Problem, problem, text_rule};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The one format of item layouts until the first release.
pub const ITEM_FORMAT: u32 = 1;
/// The layouts' folder under the bundle's `data/`.
pub const ITEMS_FOLDER: &str = "items";
/// Most parts of one layout; they stack in order and do not nest.
pub const MAX_PARTS: usize = 8;
/// Most columns of a table and fields of a form.
pub const MAX_COLUMNS: usize = 12;
/// Most actions of an item.
pub const MAX_ACTIONS: usize = 4;
/// Most rows of a table the app shows at once; the rest pages.
pub const MAX_ROWS: usize = 2000;
const MAX_NAME: usize = 64;
const MAX_POINTER: usize = 256;

/// What a cell or a field holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    Text,
    /// An integer or a decimal as text.
    Number,
    /// One of `options`.
    Choice,
    /// A row's state: `ok`, `check` or `open`. Never editable.
    State,
    /// An evidence object, shown as "p.26 Table 2-3"; opens its excerpt.
    Evidence,
}

/// A column of a table, or a field of a form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Column {
    /// The key of the value in a row object (or, for a form, in the data).
    pub id: String,
    pub title: String,
    pub kind: ValueKind,
    /// The person may change it; the change comes back in the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub editable: bool,
    /// The values of a `choice`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// How many rows of a table the person may pick.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Select {
    #[default]
    None,
    One,
    Many,
}

/// One primitive of a layout. `at` and the other `*_at` fields are JSON
/// pointers into the item's data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "part", rename_all = "snake_case", deny_unknown_fields)]
pub enum Part {
    /// A line of text read from the data.
    Text { at: String },
    /// A form: each field reads and writes `at`'s object by its id.
    Fields { at: String, fields: Vec<Column> },
    /// Rows (a list of objects at `at`), each keyed by its `key` column's
    /// value. A row's object may hold `detail`: an evidence object shown
    /// under the row when it is opened.
    Table {
        at: String,
        key: String,
        columns: Vec<Column>,
        #[serde(default)]
        select: Select,
    },
    /// Choices as cards: a list at `at` of `{"value", "title", "evidence":
    /// […], "preview"?: handle}`; one is chosen.
    Options { at: String },
    /// A document page beside a value: the evidence object at `at`, and
    /// optionally the value it speaks for at `value_at`.
    Excerpt {
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_at: Option<String>,
    },
    /// A draft's footprint or symbol, or a board region, by the handle (or
    /// the list of handles, drawn over each other) at `at`.
    Preview2d { at: String },
    /// A draft's 3D model, by the handle at `at`.
    Preview3d { at: String },
    /// A package from above, by the handle at `at`, its pins coloured by
    /// the state of the table's rows at `rows_at` (matched by `key`).
    Pinmap {
        at: String,
        rows_at: String,
        key: String,
    },
    /// What differs between the two values or handles.
    Diff { left_at: String, right_at: String },
    /// The run's tree: a list at `at` of `{"title", "done", "total",
    /// "state"}`.
    Progress { at: String },
    /// The run's decisions by group and status, from the host's ledger;
    /// any one can be reopened.
    Ledger,
}

/// A button of an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// What the answer names: `apply`, `skip`, `continue`.
    pub id: String,
    pub title: String,
    /// The one Enter takes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary: bool,
}

/// `data/items/<name>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ItemLayout {
    pub format: u32,
    /// The file's name without `.json`.
    pub name: String,
    /// The card's title; `title_at` reads it from the data instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_at: Option<String>,
    pub parts: Vec<Part>,
    /// Its buttons; none: the item takes no answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
}

/// One changed cell of a table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CellChange {
    /// The row's key.
    pub row: String,
    pub column: String,
    pub value: Value,
}

/// What a person's answer to an item carries; the app has checked every
/// value against its column's or field's kind. It reaches the module as
/// the `values` of an `answer` event, canonical (a decimal as text).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ItemAnswer {
    /// Changed fields of the item's forms, by field id.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
    /// Changed cells of its tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<CellChange>,
    /// The rows picked, by key; or the option chosen, or the side of a
    /// diff (`left`, `right`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chosen: Vec<String>,
}

fn pointer_ok(pointer: &str) -> bool {
    pointer.len() <= MAX_POINTER && (pointer.is_empty() || pointer.starts_with('/'))
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_NAME
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn check_columns(out: &mut Vec<Problem>, at: &str, columns: &[Column]) {
    if columns.is_empty() || columns.len() > MAX_COLUMNS {
        out.push(problem(at, format!("give 1 to {MAX_COLUMNS}")));
    }
    for (n, column) in columns.iter().enumerate() {
        let at = format!("{at}/{n}");
        if !id_ok(&column.id) {
            out.push(problem(format!("{at}/id"), "use a–z, 0–9, '-' and '_'"));
        }
        if columns[..n].iter().any(|c| c.id == column.id) {
            out.push(problem(
                format!("{at}/id"),
                format!("{} is used twice", column.id),
            ));
        }
        text_rule(out, &format!("{at}/title"), &column.title, MAX_TITLE);
        match column.kind {
            ValueKind::Choice if column.options.len() < 2 => {
                out.push(problem(
                    format!("{at}/options"),
                    "a choice needs two options or more",
                ));
            }
            ValueKind::State | ValueKind::Evidence if column.editable => {
                out.push(problem(
                    format!("{at}/editable"),
                    "a state or a piece of evidence is not edited",
                ));
            }
            ValueKind::Text | ValueKind::Number | ValueKind::State | ValueKind::Evidence
                if !column.options.is_empty() =>
            {
                out.push(problem(
                    format!("{at}/options"),
                    "only a choice has options",
                ));
            }
            _ => {}
        }
    }
}

impl ItemLayout {
    /// Read and check a layout's text; `origin` names it in errors.
    /// Unknown primitives and fields are refused by name.
    pub fn parse(text: &str, origin: &str) -> Result<Self, String> {
        let layout: Self =
            serde_json::from_str(text).map_err(|e| format!("item layout {origin}: {e}"))?;
        layout.check().map_err(|problems| {
            let list: Vec<String> = problems.iter().map(Problem::to_string).collect();
            format!("item layout {origin}: {}", list.join("; "))
        })?;
        Ok(layout)
    }

    /// Every rule the file alone decides, each problem naming its field.
    pub fn check(&self) -> Result<(), Vec<Problem>> {
        let mut out = Vec::new();
        if self.format != ITEM_FORMAT {
            out.push(problem(
                "/format",
                format!(
                    "format {} is not supported (this version reads format {ITEM_FORMAT})",
                    self.format
                ),
            ));
        }
        if !id_ok(&self.name) {
            out.push(problem("/name", "use a–z, 0–9, '-' and '_'"));
        }
        match (&self.title_at, self.title.is_empty()) {
            (None, true) => out.push(problem("/title", "give a title, or title_at")),
            (Some(_), false) => {
                out.push(problem("/title_at", "give a title or title_at, not both"))
            }
            (Some(pointer), true) if !pointer_ok(pointer) => {
                out.push(problem("/title_at", "is not a JSON pointer"));
            }
            (None, false) => text_rule(&mut out, "/title", &self.title, MAX_TITLE),
            _ => {}
        }
        if self.parts.is_empty() || self.parts.len() > MAX_PARTS {
            out.push(problem("/parts", format!("give 1 to {MAX_PARTS} parts")));
        }
        for (n, part) in self.parts.iter().enumerate() {
            let at = format!("/parts/{n}");
            let pointers: Vec<(&str, &str)> = match part {
                Part::Text { at: data }
                | Part::Options { at: data }
                | Part::Preview2d { at: data }
                | Part::Preview3d { at: data }
                | Part::Progress { at: data } => vec![("at", data.as_str())],
                Part::Fields { at: data, fields } => {
                    check_columns(&mut out, &format!("{at}/fields"), fields);
                    vec![("at", data.as_str())]
                }
                Part::Table {
                    at: data,
                    key,
                    columns,
                    ..
                } => {
                    check_columns(&mut out, &format!("{at}/columns"), columns);
                    if !columns.iter().any(|c| &c.id == key) {
                        out.push(problem(
                            format!("{at}/key"),
                            format!("{key} is not one of the table's columns"),
                        ));
                    }
                    vec![("at", data.as_str())]
                }
                Part::Excerpt { at: data, value_at } => std::iter::once(("at", data.as_str()))
                    .chain(value_at.as_deref().map(|p| ("value_at", p)))
                    .collect(),
                Part::Pinmap {
                    at: data,
                    rows_at,
                    key,
                } => {
                    if !id_ok(key) {
                        out.push(problem(format!("{at}/key"), "name the rows' key"));
                    }
                    vec![("at", data.as_str()), ("rows_at", rows_at.as_str())]
                }
                Part::Diff { left_at, right_at } => {
                    vec![
                        ("left_at", left_at.as_str()),
                        ("right_at", right_at.as_str()),
                    ]
                }
                Part::Ledger => Vec::new(),
            };
            for (field, pointer) in pointers {
                if !pointer_ok(pointer) {
                    out.push(problem(
                        format!("{at}/{field}"),
                        format!("{pointer:?} is not a JSON pointer"),
                    ));
                }
            }
        }
        if self.actions.len() > MAX_ACTIONS {
            out.push(problem("/actions", format!("at most {MAX_ACTIONS}")));
        }
        for (n, action) in self.actions.iter().enumerate() {
            let at = format!("/actions/{n}");
            if !id_ok(&action.id) || self.actions[..n].iter().any(|a| a.id == action.id) {
                out.push(problem(
                    format!("{at}/id"),
                    "give each action its own id of a–z, 0–9, '-' and '_'",
                ));
            }
            text_rule(&mut out, &format!("{at}/title"), &action.title, MAX_TITLE);
        }
        if self.actions.iter().filter(|a| a.primary).count() > 1 {
            out.push(problem("/actions", "one action is the primary one"));
        }
        if out.is_empty() { Ok(()) } else { Err(out) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type Fallible = std::result::Result<(), Box<dyn std::error::Error>>;

    fn pins() -> Value {
        json!({"format": 1, "name": "pins", "title_at": "/title",
            "parts": [
                {"part": "table", "at": "/rows", "key": "number", "select": "many", "columns": [
                    {"id": "number", "title": "№", "kind": "text"},
                    {"id": "name", "title": "Name", "kind": "text"},
                    {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
                     "options": ["input", "output", "bidirectional"]},
                    {"id": "source", "title": "Source", "kind": "evidence"},
                    {"id": "state", "title": "State", "kind": "state"}]},
                {"part": "pinmap", "at": "/package", "rows_at": "/rows", "key": "number"},
                {"part": "excerpt", "at": "/open/source", "value_at": "/open/direction"}],
            "actions": [{"id": "confirm", "title": "Confirm the open rows"},
                        {"id": "continue", "title": "Continue", "primary": true}]})
    }

    #[test]
    fn a_layout_is_primitives_bound_to_data_by_pointers() -> Fallible {
        let layout = ItemLayout::parse(&pins().to_string(), "pins")?;
        assert_eq!(layout.parts.len(), 3);
        let Part::Table {
            columns, select, ..
        } = &layout.parts[0]
        else {
            return Err("a table first".into());
        };
        assert_eq!(*select, Select::Many);
        assert!(columns[2].editable && !columns[4].editable);
        // It serialises as it was read.
        assert_eq!(serde_json::to_value(&layout)?, pins());
        Ok(())
    }

    #[test]
    fn what_the_app_cannot_draw_or_bind_is_refused_naming_it() -> Fallible {
        let refused = |edit: &dyn Fn(&mut Value)| {
            let mut value = pins();
            edit(&mut value);
            ItemLayout::parse(&value.to_string(), "pins")
                .err()
                .unwrap_or_default()
        };
        // A primitive the app does not have: no markup, no drawing.
        let html = refused(&|v| v["parts"][0] = json!({"part": "html", "at": "/body"}));
        assert!(html.contains("html") && html.contains("table"), "{html}");
        for (edit, at) in [
            (json!(["parts", 0, "key", "pad"]), "/parts/0/key"),
            (json!(["parts", 0, "at", "rows"]), "/parts/0/at"),
            (
                json!(["parts", 0, "columns", 4, "editable", true]),
                "/parts/0/columns/4/editable",
            ),
            (
                json!(["parts", 0, "columns", 2, "options", ["input"]]),
                "/parts/0/columns/2/options",
            ),
            (
                json!(["parts", 0, "columns", 1, "id", "number"]),
                "/parts/0/columns/1/id",
            ),
            (json!(["actions", 0, "primary", true]), "/actions"),
            (json!(["format", 2]), "/format"),
        ] {
            let path = edit.as_array().cloned().unwrap_or_default();
            let why = refused(&|v| {
                let Some((value, keys)) = path.split_last() else {
                    return;
                };
                let mut at = &mut *v;
                for key in keys {
                    at = match key {
                        Value::String(k) => &mut at[k.as_str()],
                        Value::Number(n) => {
                            &mut at[usize::try_from(n.as_u64().unwrap_or(0)).unwrap_or(0)]
                        }
                        _ => return,
                    };
                }
                *at = value.clone();
            });
            assert!(why.contains(at), "{at}: {why}");
        }
        let both = refused(&|v| v["title"] = json!("Pins"));
        assert!(both.contains("/title_at"), "{both}");
        Ok(())
    }

    #[test]
    fn an_answer_is_typed_changes_and_choices() -> Fallible {
        let answer: ItemAnswer = serde_json::from_value(json!({
            "cells": [{"row": "15", "column": "direction", "value": "bidirectional"}],
            "chosen": ["15", "60"]}))?;
        assert_eq!(answer.cells[0].row, "15");
        assert!(answer.fields.is_empty());
        assert!(serde_json::from_value::<ItemAnswer>(json!({"html": "<b>"})).is_err());
        Ok(())
    }
}
