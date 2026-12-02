//! `table`: the plugin's rows as the app's one list table
//! ([`crate::list`]): typed columns, the rows' state, selection, a tree,
//! and editable cells.
//!
//! Keys are the list's (the host's keymap): arrows move, Space and the
//! modifiers select, Enter or F2 edits the row's cell, Esc cancels and Tab
//! commits and moves on to the next editable cell, of this row and then
//! of the next. A click on an editable cell edits it. A value is checked
//! against its column's kind when it is committed; refused text stays in
//! the field, marked, with why under the row.
use super::fields::checked;
use super::{Draw, read, shown};
use crate::list::table::{self, Cell, ColumnSpec};
use crate::list::{Effect, Layout, Line, ListState, ListTokens, ListView, RowKey, edit, motion, view};
use egui::Ui;
use serde_json::Value;
use sparksmith_items::{CellChange, Column, ItemAnswer, Select, ValueKind};

/// Most rows a table shows at once before it scrolls.
const SHOWN_ROWS: usize = 12;

/// The plugin's table part.
pub(super) struct Spec<'a> {
    pub id: &'a str,
    pub at: &'a str,
    pub key: &'a str,
    pub columns: &'a [Column],
    pub select: Select,
    pub tree: bool,
}

/// A table's editor and refusal between frames.
#[derive(Clone, Debug, Default)]
pub(crate) struct TableState {
    /// The cell being edited: its row's key, its column and the text.
    editing: Option<Editing>,
    /// Why the last commit was refused, by row key.
    refused: Option<(String, String)>,
}

#[derive(Clone, Debug)]
struct Editing {
    row: String,
    column: usize,
    text: String,
    start: bool,
}

/// One shown row: its key text, its object, its depth and its parent.
struct Row<'v> {
    key: String,
    object: &'v Value,
    parent: Option<String>,
    has_children: bool,
}

/// The rows at `at`, and with `tree` their children under them, in order.
fn rows<'v>(list: &'v Value, key: &str, tree: bool) -> Vec<Row<'v>> {
    fn walk<'v>(out: &mut Vec<Row<'v>>, list: &'v Value, key: &str, tree: bool, parent: Option<&str>) {
        for object in list.as_array().into_iter().flatten() {
            if out.len() >= sparksmith_items::MAX_ROWS {
                return;
            }
            let children = &object["children"];
            let has_children = tree && children.as_array().is_some_and(|c| !c.is_empty());
            let text = shown(&object[key]);
            out.push(Row { key: text.clone(), object, parent: parent.map(str::to_owned), has_children });
            if has_children {
                walk(out, children, key, tree, Some(&text));
            }
        }
    }
    let mut out = Vec::new();
    walk(&mut out, list, key, tree, None);
    out
}

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, spec: &Spec<'_>, data: &Value, suffix: &str) {
    let part = format!("{}{suffix}", spec.id);
    let l = ListTokens::get(ui.ctx());
    let list = read(data, spec.at);
    let rows = rows(list, spec.key, spec.tree);
    let live = draw.live();
    let mut tstate = draw.state.tables.remove(&part).unwrap_or_default();
    // The values shown: the data, then what the person changed.
    let value_of = |answer: &ItemAnswer, row: &Row<'_>, column: &Column| -> Value {
        answer
            .cells
            .iter()
            .find(|c| c.part == part && c.row == row.key && c.column == column.id)
            .map(|c| c.value.clone())
            .unwrap_or_else(|| row.object[&column.id].clone())
    };
    let texts: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            spec.columns
                .iter()
                .map(|c| {
                    let v = value_of(&draw.state.answer, row, c);
                    match c.kind {
                        ValueKind::State => sparksmith_items::state_word(&v),
                        ValueKind::Link => v.as_str().and_then(link_host).map_or_else(|| shown(&v), str::to_owned),
                        _ => shown(&v),
                    }
                })
                .collect()
        })
        .collect();
    let specs: Vec<ColumnSpec<'_>> = spec
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let priority = u8::try_from(spec.columns.len() - i).unwrap_or(u8::MAX);
            if c.kind == ValueKind::Number { ColumnSpec::number(&c.title, 40.0, priority) } else { ColumnSpec::text(&c.title, 40.0, priority) }
        })
        .collect();
    let editing_at =
        |r: usize, c: usize, t: &TableState| t.editing.as_ref().is_some_and(|e| rows.get(r).is_some_and(|row| row.key == e.row) && e.column == c);
    let cells: Vec<Vec<Cell<'_>>> = texts
        .iter()
        .enumerate()
        .map(|(r, row)| {
            row.iter()
                .enumerate()
                .map(|(c, text)| {
                    let column = &spec.columns[c];
                    if editing_at(r, c, &tstate) {
                        Cell::Empty
                    } else if column.id == spec.key {
                        Cell::Strong(text)
                    } else if column.kind == ValueKind::Number {
                        Cell::Number(text)
                    } else if column.kind == ValueKind::Link
                        && rows.get(r).and_then(|row| row.object[&column.id].as_str()).and_then(link_host).is_some()
                    {
                        Cell::Link(text)
                    } else if column.editable && live {
                        Cell::Text(text)
                    } else {
                        Cell::Dim(text)
                    }
                })
                .collect()
        })
        .collect();
    let id = ui.make_persistent_id(("item-table", &part));
    let width = ui.available_width();
    let layout = table::layout(ui, &specs, width, cells.iter().map(Vec::as_slice));
    let mut state = ListState::load(ui.ctx(), id);
    if let Some(column) = table::header(ui, id.with("header"), &specs, &layout, state.sort) {
        state.sort = Some(crate::list::Sort::clicked(state.sort, column));
        state.clone().store(ui.ctx(), id);
    }
    let lines: Vec<Line<'_>> = rows
        .iter()
        .map(|row| {
            let mut line = Line::item(RowKey::of(&row.key), &row.key);
            if let Some(parent) = &row.parent {
                line = line.under(RowKey::of(parent));
            }
            if row.has_children {
                line.fold = if state.folded.contains(&RowKey::of(&row.key)) { crate::list::Fold::Folded } else { crate::list::Fold::Open };
            }
            line
        })
        .collect();
    // A folded row hides what is under it.
    let hidden = |row: &Row<'_>| {
        let mut parent = row.parent.clone();
        while let Some(p) = parent {
            if state.folded.contains(&RowKey::of(&p)) {
                return true;
            }
            parent = rows.iter().find(|r| r.key == p).and_then(|r| r.parent.clone());
        }
        false
    };
    let shown_lines: Vec<Line<'_>> = lines.iter().zip(&rows).filter(|(_, row)| !hidden(row)).map(|(line, _)| line.clone()).collect();
    if rows.is_empty() {
        view::empty(ui, "No rows", "");
        draw.state.tables.insert(part, tstate);
        return;
    }
    let refused_row = tstate.refused.as_ref().map(|(row, why)| (RowKey::of(row), why.clone()));
    let list_view = ListView {
        role: egui::Role::Grid,
        multiple: spec.select == Select::Many,
        editing: tstate.editing.is_some(),
        click_edits: live,
        error: refused_row.as_ref().map(|(k, why)| (*k, why.as_str())),
        ..ListView::new(id, spec.id, Layout::Bounded { rows: SHOWN_ROWS })
    };
    let index_of = |key: RowKey| rows.iter().position(|r| RowKey::of(&r.key) == key);
    let mut clicked_cell: Option<(usize, usize)> = None;
    let out = list_view.show(ui, &shown_lines, |ui, rect, line, cx| {
        let r = index_of(line.key).unwrap_or(0);
        let row_cells = cells.get(r).map_or(&[][..], Vec::as_slice);
        let response = table::row(ui, cx.id, rect, line.key, &specs, &layout, row_cells, cx.selected, false, cx.cursor, r);
        if response.clicked
            && let Some(pointer) = ui.ctx().pointer_interact_pos()
        {
            for c in 0..spec.columns.len() {
                if layout.cell(rect, c, l.pad_x).is_some_and(|cell| cell.contains(pointer)) {
                    clicked_cell = Some((r, c));
                }
            }
        }
        response
    });
    // A link cell is a link widget over its painted words: the person's
    // click (or the AccessKit click) opens it through the host, in their
    // own browser. Answered items keep their links.
    let links: Vec<usize> = spec.columns.iter().enumerate().filter(|(_, c)| c.kind == ValueKind::Link).map(|(i, _)| i).collect();
    for (key, rect) in &out.value_rects {
        let Some(row) = index_of(*key).and_then(|r| rows.get(r)) else { continue };
        for &c in &links {
            let column = &spec.columns[c];
            let Some(url) = row.object[&column.id].as_str() else { continue };
            let (Some(host), Some(cell)) = (link_host(url), layout.cell(*rect, c, l.pad_x)) else { continue };
            let name = format!("{}: {host}", column.title);
            let response = ui.interact(cell, id.with(("link", &row.key, c)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &name));
            let response = response.on_hover_text(url);
            if response.clicked() {
                draw.host.open_link(url);
            }
        }
    }
    let editable: Vec<usize> = spec.columns.iter().enumerate().filter(|(_, c)| c.editable && edits(c.kind)).map(|(i, _)| i).collect();
    let open_edit = |r: usize, c: usize, tstate: &mut TableState, answer: &ItemAnswer| {
        if let Some(row) = rows.get(r) {
            let column = &spec.columns[c];
            tstate.editing = Some(Editing { row: row.key.clone(), column: c, text: shown(&value_of(answer, row, column)), start: true });
        }
    };
    if live {
        if let Some((r, c)) = clicked_cell
            && editable.contains(&c)
        {
            open_edit(r, c, &mut tstate, &draw.state.answer);
        }
        for effect in &out.effects {
            match effect {
                Effect::Activate(key) => {
                    if let (Some(r), Some(c)) = (index_of(*key), editable.first()) {
                        open_edit(r, *c, &mut tstate, &draw.state.answer);
                    }
                }
                Effect::CancelEdit => {
                    tstate.editing = None;
                    tstate.refused = None;
                }
                Effect::Fold(key, fold) => {
                    let mut s = out.state.clone();
                    if *fold {
                        s.folded.insert(*key);
                    } else {
                        s.folded.remove(key);
                    }
                    s.store(ui.ctx(), id);
                }
                Effect::Selected if spec.select != Select::None => {
                    let keys: Vec<String> =
                        rows.iter().filter(|r| out.state.selection.contains(&RowKey::of(&r.key))).map(|r| r.key.clone()).collect();
                    let mut change = ItemAnswer::default();
                    change.chosen.insert(part.clone(), keys);
                    draw.change(&part, change);
                }
                _ => {}
            }
        }
    }
    // The cell being edited, over its row.
    let mut commit: Option<(String, usize, Value, bool)> = None;
    if let Some(editing) = &mut tstate.editing {
        let rect =
            out.value_rects.iter().find(|(k, _)| *k == RowKey::of(&editing.row)).and_then(|(_, rect)| layout.cell(*rect, editing.column, l.pad_x));
        let column = &spec.columns[editing.column];
        match rect {
            Some(rect) => {
                let invalid = tstate.refused.as_ref().is_some_and(|(row, _)| *row == editing.row);
                let label = format!("{} of {}", column.title, editing.row);
                let result =
                    edit::field(ui, id.with(("edit", &editing.row, editing.column)), rect, &mut editing.text, invalid, &mut editing.start, &label);
                match result {
                    edit::Edit::Open => {}
                    edit::Edit::Cancel => {
                        tstate.editing = None;
                        tstate.refused = None;
                        list_view.request_focus(ui.ctx());
                    }
                    edit::Edit::Commit | edit::Edit::CommitNext => match checked(column, &editing.text) {
                        Ok(value) => commit = Some((editing.row.clone(), editing.column, value, result == edit::Edit::CommitNext)),
                        Err(why) => {
                            // The field keeps the keyboard, its text selected to type over.
                            editing.start = true;
                            tstate.refused = Some((editing.row.clone(), why));
                        }
                    },
                }
            }
            // Its row left the view (folded, filtered): the edit ends.
            None => tstate.editing = None,
        }
    }
    if let Some((row, column, value, next)) = commit {
        tstate.refused = None;
        tstate.editing = None;
        motion::start_flash(ui.ctx(), id, RowKey::of(&row));
        let column_id = spec.columns[column].id.clone();
        let mut change = ItemAnswer::default();
        change.cells.push(CellChange { part: part.clone(), row: row.clone(), column: column_id, value });
        draw.change(&part, change);
        // Tab: the next editable cell of this row, else the first of the next.
        let following = editable.iter().copied().find(|c| *c > column);
        let r = rows.iter().position(|x| x.key == row);
        match (next, following, r) {
            (true, Some(c), Some(r)) => open_edit(r, c, &mut tstate, &draw.state.answer),
            (true, None, Some(r)) if r + 1 < rows.len() => {
                if let Some(c) = editable.first() {
                    open_edit(r + 1, *c, &mut tstate, &draw.state.answer);
                }
            }
            _ => list_view.request_focus(ui.ctx()),
        }
    }
    // The cursor row's detail: its evidence under the table.
    if let Some(r) = out.state.cursor.and_then(index_of)
        && let Some(detail) = rows.get(r).map(|row| &row.object["detail"])
        && detail.is_object()
    {
        super::run::evidence(ui, draw.host, detail, None);
    }
    let checked_rows =
        |word: &str| rows.iter().filter(|r| spec.columns.iter().any(|c| c.kind == ValueKind::State && r.object[&c.id] == word)).count();
    let mut footer = if rows.len() == 1 { "1 row".to_owned() } else { format!("{} rows", rows.len()) };
    if spec.columns.iter().any(|c| c.kind == ValueKind::State) {
        footer.push_str(&format!(
            " \u{b7} {} settled \u{b7} {} to check \u{b7} {} open",
            checked_rows("ok"),
            checked_rows("check"),
            checked_rows("open")
        ));
    }
    if !out.state.selection.is_empty() {
        footer.push_str(&format!(" \u{b7} {} selected", out.state.selection.len()));
    }
    view::footer(ui, &footer);
    if draw.item.active && !draw.state.focused {
        draw.state.focused = true;
        list_view.request_focus(ui.ctx());
    }
    draw.state.tables.insert(part, tstate);
}

/// Whether a cell of this kind is typed into.
fn edits(kind: ValueKind) -> bool {
    matches!(kind, ValueKind::Text | ValueKind::Number | ValueKind::Choice | ValueKind::Toggle)
}

/// The host of an `http` or `https` address, as a link cell shows it;
/// `None` for anything else, which shows as its text and opens nothing.
pub(crate) fn link_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    let plain = url.chars().all(|c| c.is_ascii_graphic());
    (plain && !host.is_empty()).then_some(host)
}
