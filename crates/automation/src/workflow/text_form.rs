//! An item's text form: what a client without the window (an MCP client,
//! a replay read as text) is shown of an item and asked to answer
//! (`docs/design/decision-engine.md` §4.9). It is drawn from the same
//! layout and data as the window, with the same words for values
//! (`items::shown`, `items::state_word`):
//!
//! - containers: their parts in order, under their titles (a tab's, a
//!   section's); an `each` once for every element;
//! - `fields` and `options`: the question and its choices, each line
//!   saying what it answers by (`field <id>`, `choose <id>`);
//! - `table`: the rows as a compact table, the open and to-check rows
//!   first and the settled ones as a count; the editable columns with
//!   what they take;
//! - `excerpt`: "p.41 Table 5-1: “VDD 3.0 to 3.6 V”" beside its value;
//! - `progress` and `ledger`: counts as text;
//! - a component drawn only in the window (an image, a preview, a canvas,
//!   a pin map, a diff, a chart, a drawing): a note that it needs the
//!   window;
//! - the actions last, the primary one marked.
use super::items::{
    Column, ItemLayout, Part, Select, TextStyle, ValueKind, evidence_line, shown, state_word,
};
use serde_json::Value;
use std::fmt::Write as _;

/// Most rows of one table the text form lists; the rest are counted.
pub const MAX_TEXT_ROWS: usize = 50;

/// One decision of the run's ledger, for `ledger`'s counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerLine {
    pub group: String,
    pub status: String,
}

/// The text form of `layout` over `data` (its `large` arrangement when
/// `large` and it has one); `ledger` is the run's decisions.
pub fn text_form(layout: &ItemLayout, data: &Value, large: bool, ledger: &[LedgerLine]) -> String {
    let mut out = String::new();
    let title = match &layout.title_at {
        Some(at) => shown(read(data, at)),
        None => layout.title.clone(),
    };
    let _ = writeln!(out, "# {title}");
    let parts = if large && !layout.large.is_empty() {
        &layout.large
    } else {
        &layout.parts
    };
    let mut form = Form {
        out: &mut out,
        ledger,
    };
    form.parts(parts, data, "", 0);
    if !layout.actions.is_empty() {
        let actions: Vec<String> = layout
            .actions
            .iter()
            .map(|a| {
                if a.primary {
                    format!("{} [{}] (primary)", a.title, a.id)
                } else {
                    format!("{} [{}]", a.title, a.id)
                }
            })
            .collect();
        let _ = writeln!(out, "Answer with: {}", actions.join(", "));
    }
    out
}

fn read<'v>(data: &'v Value, at: &str) -> &'v Value {
    data.pointer(at).unwrap_or(&Value::Null)
}

/// A table part's columns and keys.
#[derive(Clone, Copy)]
struct TableSpec<'a> {
    id: &'a str,
    key: &'a str,
    columns: &'a [Column],
    select: Select,
    tree: bool,
}

struct Form<'o, 'l> {
    out: &'o mut String,
    ledger: &'l [LedgerLine],
}

impl Form<'_, '_> {
    fn line(&mut self, depth: usize, text: &str) {
        let _ = writeln!(self.out, "{}{text}", "  ".repeat(depth));
    }

    fn parts(&mut self, parts: &[Part], data: &Value, suffix: &str, depth: usize) {
        for part in parts {
            self.part(part, data, suffix, depth);
        }
    }

    fn part(&mut self, part: &Part, data: &Value, suffix: &str, depth: usize) {
        match part {
            Part::Stack { parts } | Part::Row { parts } | Part::Grid { parts, .. } => {
                self.parts(parts, data, suffix, depth);
            }
            Part::Tabs { id, tabs } => {
                for tab in tabs {
                    self.line(
                        depth,
                        &format!("## {} (tab {}, choose {id}{suffix})", tab.title, tab.id),
                    );
                    self.parts(&tab.parts, data, suffix, depth + 1);
                }
            }
            Part::Section { title, parts, .. } => {
                self.line(depth, &format!("## {title}"));
                self.parts(parts, data, suffix, depth + 1);
            }
            Part::Each { at, parts } => {
                for (i, element) in read(data, at)
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(super::items::MAX_ROWS)
                    .enumerate()
                {
                    self.line(depth, &format!("- [{}]", i + 1));
                    self.parts(parts, element, &format!("{suffix}/{i}"), depth + 1);
                }
            }
            Part::Text { at, style } => {
                let text = shown(read(data, at));
                let text = match style {
                    TextStyle::Heading => format!("**{text}**"),
                    TextStyle::Code => format!("`{text}`"),
                    TextStyle::Body | TextStyle::Note => text,
                };
                self.line(depth, &text);
            }
            Part::Fields { at, fields } => {
                let object = read(data, at);
                for column in fields {
                    let value = shown(&object[&column.id]);
                    let answer = if column.editable {
                        format!(" (field {}{suffix}: {})", column.id, takes(column))
                    } else {
                        String::new()
                    };
                    self.line(depth, &format!("{}: {value}{answer}", column.title));
                }
            }
            Part::Table {
                id,
                at,
                key,
                columns,
                select,
                tree,
            } => {
                let spec = TableSpec {
                    id,
                    key,
                    columns,
                    select: *select,
                    tree: *tree,
                };
                self.table(&spec, read(data, at), suffix, depth);
            }
            Part::Options { id, at } => {
                self.line(depth, &format!("Choose one (choose {id}{suffix}):"));
                for option in read(data, at).as_array().into_iter().flatten() {
                    let evidence: Vec<String> = option["evidence"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(cited)
                        .collect();
                    let tail = if evidence.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", evidence.join("; "))
                    };
                    self.line(
                        depth + 1,
                        &format!(
                            "- {} [{}]{tail}",
                            shown(&option["title"]),
                            shown(&option["value"])
                        ),
                    );
                }
            }
            Part::Excerpt { at, value_at } => {
                let value = value_at
                    .as_deref()
                    .map(|v| format!(" = {}", shown(read(data, v))))
                    .unwrap_or_default();
                self.line(depth, &format!("{}{value}", cited(read(data, at))));
            }
            Part::Progress { at } => {
                for row in read(data, at).as_array().into_iter().flatten() {
                    let total = row["total"].as_u64().unwrap_or(0);
                    let count = if total > 0 {
                        format!(" {} of {total}", row["done"].as_u64().unwrap_or(0))
                    } else {
                        String::new()
                    };
                    let state = shown(&row["state"]);
                    let state = if state.is_empty() {
                        state
                    } else {
                        format!(", {state}")
                    };
                    self.line(depth, &format!("{}:{count}{state}", shown(&row["title"])));
                }
            }
            Part::Ledger => {
                let mut counts: Vec<(&str, usize)> = Vec::new();
                for line in self.ledger {
                    match counts.iter_mut().find(|(s, _)| *s == line.status) {
                        Some((_, n)) => *n += 1,
                        None => counts.push((&line.status, 1)),
                    }
                }
                let text: Vec<String> = counts
                    .iter()
                    .map(|(s, n)| format!("{n} {}", s.replace('_', " ")))
                    .collect();
                let text = if text.is_empty() {
                    "Decisions: none yet".to_owned()
                } else {
                    format!("Decisions: {}", text.join(", "))
                };
                self.line(depth, &text);
            }
            Part::Button { .. } | Part::Separator => {}
            Part::Image { .. }
            | Part::Preview2d { .. }
            | Part::Preview3d { .. }
            | Part::Canvas { .. }
            | Part::Pinmap { .. }
            | Part::Diff { .. }
            | Part::Chart { .. }
            | Part::Drawing { .. } => {
                let name = super::items::name_of(part);
                self.line(
                    depth,
                    &format!("({name}: open the item in the window to see it)"),
                );
            }
        }
    }

    fn table(&mut self, spec: &TableSpec<'_>, list: &Value, suffix: &str, depth: usize) {
        let TableSpec {
            id,
            key,
            columns,
            select,
            tree,
        } = *spec;
        let mut rows: Vec<&Value> = Vec::new();
        fn walk<'v>(out: &mut Vec<&'v Value>, list: &'v Value, tree: bool) {
            for row in list.as_array().into_iter().flatten() {
                out.push(row);
                if tree {
                    walk(out, &row["children"], tree);
                }
            }
        }
        walk(&mut rows, list, tree);
        let state = columns.iter().find(|c| c.kind == ValueKind::State);
        let settled = |row: &Value| state.is_some_and(|s| row[&s.id] == "ok");
        let mut listed: Vec<&Value> = rows.iter().copied().filter(|r| !settled(r)).collect();
        // Open rows before the ones to check.
        if let Some(s) = state {
            listed.sort_by_key(|r| if r[&s.id] == "open" { 0 } else { 1 });
        }
        let settled_count = rows.len() - listed.len();
        let mut heading = format!("Table {id}{suffix}: {} rows", rows.len());
        if state.is_some() {
            let _ = write!(heading, ", {settled_count} settled");
        }
        self.line(depth, &heading);
        let titles: Vec<String> = columns
            .iter()
            .map(|c| {
                if c.editable {
                    format!("{}*", c.title)
                } else {
                    c.title.clone()
                }
            })
            .collect();
        self.line(depth, &format!("| {} |", titles.join(" | ")));
        for row in listed.iter().take(MAX_TEXT_ROWS) {
            let cells: Vec<String> = columns
                .iter()
                .map(|c| {
                    if c.kind == ValueKind::State {
                        state_word(&row[&c.id])
                    } else {
                        shown(&row[&c.id])
                    }
                })
                .collect();
            self.line(depth, &format!("| {} |", cells.join(" | ")));
        }
        if listed.len() > MAX_TEXT_ROWS {
            self.line(depth, &format!("… {} more", listed.len() - MAX_TEXT_ROWS));
        }
        if settled_count > 0 {
            self.line(depth, &format!("({settled_count} settled rows not listed)"));
        }
        for column in columns.iter().filter(|c| c.editable) {
            self.line(
                depth,
                &format!(
                    "* {}: cells {{row: {key}, column: {}, value: {}}}",
                    column.title,
                    column.id,
                    takes(column)
                ),
            );
        }
        match select {
            Select::None => {}
            Select::One => self.line(
                depth,
                &format!("Pick one row (choose {id}{suffix}: [{key}])"),
            ),
            Select::Many => self.line(
                depth,
                &format!("Pick rows (choose {id}{suffix}: [{key}, …])"),
            ),
        }
    }
}

/// What a value of `column` takes, in words.
fn takes(column: &Column) -> String {
    match column.kind {
        ValueKind::Text => "text".into(),
        ValueKind::Number => "a number".into(),
        ValueKind::Choice => format!("one of {}", column.options.join(", ")),
        ValueKind::Toggle => "on or off".into(),
        ValueKind::State | ValueKind::Evidence | ValueKind::Object | ValueKind::Link => {
            "not edited".into()
        }
    }
}

/// An evidence object with its quoted words: "p.41 Table 5-1: “…”".
fn cited(evidence: &Value) -> String {
    let line = evidence_line(evidence);
    match evidence["quote"].as_str() {
        Some(quote) if !quote.is_empty() => format!("{line}: \u{201c}{quote}\u{201d}"),
        _ => line,
    }
}

#[cfg(test)]
mod tests;
