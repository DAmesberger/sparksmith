//! Items a plugin shows (`docs/decision-engine.md`, "Items"): a layout of
//! the app's components, bound to the item's data by JSON pointers. A
//! plugin composes; the app draws. No markup, no colours, no fonts and no
//! code of a plugin runs in the window.
//!
//! A layout is a file of the bundle, `data/items/<name>.json`
//! ([`ItemLayout`]): a tree of components ([`Part`]), containers holding
//! others in any arrangement within [`MAX_DEPTH`] and [`MAX_NODES`]. The
//! module asks for an item by the layout's name with the item's data
//! (`sparksmith_generator_abi::step::Request::Item`) and says where it is
//! drawn: in the conversation, as its own window, or in a place the
//! manifest contributes. What the person does comes back typed
//! ([`ItemAnswer`]). The app offers every item as a larger window and
//! back; `large` gives that window its own arrangement.
//!
//! The components are the app's own, generic over every plugin: the app
//! learns what a table or a page excerpt is, never what a pin table is. A
//! layout naming a component this app does not have fails its load check
//! by name, and its plugin is listed as unavailable with the reason.
//!
//! Conventions of an item's data that the app resolves:
//! - an **evidence** object is `{"source", "reference", "page", "location",
//!   "quote"}` as on the wire; for a document page the app renders the page
//!   and finds the quote on it;
//! - a **handle** is text the host issued (`draft:26`, `blob:…`);
//! - an **object** is the id of something in the design; choosing it
//!   selects it in the editor;
//! - a row's **state** is `ok`, `check` or `open`;
//! - a **drawing** is a [`Drawing`]: typed shapes in the theme's roles.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Bytes of a title: an item's, an action's, a tab's, and a plugin
/// file's.
pub const MAX_TITLE: usize = 60;

/// A refusal of a plugin file (an item layout, a workflow): where, and
/// why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The field, as a JSON pointer into the file (`/steps/3/call`).
    pub at: String,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.at.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.at, self.message)
        }
    }
}

/// A [`Problem`] at `at`.
pub fn problem(at: impl Into<String>, message: impl Into<String>) -> Problem {
    Problem {
        at: at.into(),
        message: message.into(),
    }
}

/// Text of 1 to `max` bytes, not blank.
pub fn text_rule(out: &mut Vec<Problem>, at: &str, text: &str, max: usize) {
    if text.trim().is_empty() || text.len() > max {
        out.push(problem(at, format!("give 1 to {max} bytes of text")));
    }
}

/// The one format of item layouts until the first release.
pub const ITEM_FORMAT: u32 = 1;
/// The layouts' folder under the bundle's `data/`.
pub const ITEMS_FOLDER: &str = "items";
/// Most components of one arrangement, counted through every container.
pub const MAX_NODES: usize = 256;
/// Deepest nesting of containers.
pub const MAX_DEPTH: usize = 6;
/// Most components directly in one container, and tabs of one `tabs`.
pub const MAX_CHILDREN: usize = 32;
/// Most columns of a table, fields of a form and series of a chart.
pub const MAX_COLUMNS: usize = 16;
/// Most actions of an item.
pub const MAX_ACTIONS: usize = 8;
/// Most rows of a table the app shows at once; the rest pages.
pub const MAX_ROWS: usize = 2000;
/// Most shapes of a drawing, and points of one path.
pub const MAX_SHAPES: usize = 4096;
/// Largest coordinate of a drawing, either sign.
pub const MAX_COORDINATE: i64 = 1 << 40;
const MAX_NAME: usize = 64;
const MAX_POINTER: usize = 256;
const MAX_LABEL: usize = 200;

/// What a cell or a field holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    Text,
    /// An integer or a decimal as text.
    Number,
    /// One of `options`.
    Choice,
    /// On or off.
    Toggle,
    /// A row's state: `ok`, `check` or `open`. Never editable.
    State,
    /// An evidence object, shown as "p.26 Table 2-3 · esp32-s31.pdf"; opens its excerpt.
    Evidence,
    /// The id of an object of the design; choosing it selects it in the
    /// editor. Never editable.
    Object,
    /// An `http` or `https` address, shown as its host. The person's click
    /// opens it in their own browser; the app never fetches it. Never
    /// editable.
    Link,
}

/// A column of a table, or a field of a form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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

/// How many rows, options or objects the person may pick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Select {
    #[default]
    None,
    One,
    Many,
}

/// How a line of text reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TextStyle {
    #[default]
    Body,
    Heading,
    /// Smaller and quieter.
    Note,
    /// Fixed width, as written.
    Code,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    Bar,
    Line,
    Scatter,
}

/// One tab of a `tabs` container.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Tab {
    pub id: String,
    pub title: String,
    pub parts: Vec<Part>,
}

/// One component of a layout. `at` and the other `*_at` fields are JSON
/// pointers into the item's data; inside an `each` they read the element.
/// A component the person answers through has an `id`, which the answer
/// names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "part", rename_all = "snake_case", deny_unknown_fields)]
pub enum Part {
    /// Its parts under each other.
    Stack { parts: Vec<Part> },
    /// Its parts beside each other; under each other where the room is
    /// too narrow.
    Row { parts: Vec<Part> },
    /// Its parts in `columns` columns, row by row.
    Grid { columns: u32, parts: Vec<Part> },
    /// One of its tabs at a time.
    Tabs { id: String, tabs: Vec<Tab> },
    /// Its parts under a title that folds them away.
    Section {
        title: String,
        parts: Vec<Part>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        collapsed: bool,
    },
    /// Its parts once for every element of the list at `at`. The id of an
    /// answering part inside is followed by `/` and the element's index.
    Each { at: String, parts: Vec<Part> },
    /// A line of text read from the data.
    Text {
        at: String,
        #[serde(default)]
        style: TextStyle,
    },
    /// A form: each field reads and writes `at`'s object by its id.
    Fields { at: String, fields: Vec<Column> },
    /// Rows (a list of objects at `at`), each keyed by its `key` column's
    /// value. A row's object may hold `detail`: an evidence object shown
    /// under the row when it is opened. With `tree`, a row's `children`
    /// are rows under it.
    Table {
        id: String,
        at: String,
        key: String,
        columns: Vec<Column>,
        #[serde(default)]
        select: Select,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tree: bool,
    },
    /// Choices as cards: a list at `at` of `{"value", "title", "evidence":
    /// […], "preview"?: handle}`; one is chosen.
    Options { id: String, at: String },
    /// A document page beside a value: the evidence object at `at`, and
    /// optionally the value it speaks for at `value_at`.
    Excerpt {
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_at: Option<String>,
    },
    /// A picture the host holds, by the handle at `at`: a rendered page, a
    /// file the person attached, a rendering the app made.
    Image { at: String },
    /// A draft's footprint or symbol, or a board region, by the handle (or
    /// the list of handles, drawn over each other) at `at`. Still.
    Preview2d { at: String },
    /// A draft's 3D model, by the handle at `at`; it turns.
    Preview3d { at: String },
    /// A live view of a draft or of a region of the design, by the handle
    /// at `at`, drawn and navigated as in the editor. `overlay_at` is a
    /// [`Drawing`] in the design's nanometres drawn over it. With `select`
    /// the person picks objects; with `pointer` every press, drag and
    /// release reaches the plugin ([`Pointer`]).
    Canvas {
        id: String,
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overlay_at: Option<String>,
        #[serde(default)]
        select: Select,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pointer: bool,
    },
    /// A package from above, by the handle at `at`, its pins coloured by
    /// the state of the table's rows at `rows_at` (matched by `key`).
    Pinmap {
        id: String,
        at: String,
        rows_at: String,
        key: String,
    },
    /// What differs between the two values or handles.
    Diff {
        id: String,
        left_at: String,
        right_at: String,
    },
    /// Rows at `at` as a chart: `x` names the column along the axis, `y`
    /// the columns drawn as series. Choosing a mark answers its row.
    Chart {
        id: String,
        at: String,
        kind: ChartKind,
        x: String,
        y: Vec<String>,
    },
    /// The [`Drawing`] at `at`. A shape with an id can be chosen.
    Drawing { id: String, at: String },
    /// The run's tree: a list at `at` of `{"title", "done", "total",
    /// "state"}`.
    Progress { at: String },
    /// The run's decisions by group and status, from the host's ledger;
    /// any one can be reopened.
    Ledger,
    /// One of the item's `actions`, placed here instead of in the footer.
    Button { action: String },
    /// A thin line between parts.
    Separator,
}

/// A button of an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ItemLayout {
    pub format: u32,
    /// The file's name without `.json`.
    pub name: String,
    /// The item's title; `title_at` reads it from the data instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_at: Option<String>,
    /// The arrangement, top to bottom.
    pub parts: Vec<Part>,
    /// The arrangement of the item's own window, when it differs: the same
    /// data with more room. Empty: `parts`, given the window's room.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub large: Vec<Part>,
    /// Its buttons, in the footer unless a `button` places one; none: the
    /// item takes no answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
}

/// One changed cell of a table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CellChange {
    /// The table's id.
    pub part: String,
    /// The row's key.
    pub row: String,
    pub column: String,
    pub value: Value,
}

/// What the pointer does on a canvas that asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Press,
    Drag,
    Release,
}

/// The pointer on a canvas: where, on what, with which keys held.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Pointer {
    /// The canvas's id.
    pub part: String,
    pub phase: Phase,
    /// The point in the design's nanometres, snapped as the editor snaps.
    pub at: [i64; 2],
    /// Ids of the objects under it, the nearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hit: Vec<String>,
    /// The modifier keys held: `shift`, `alt`, `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

/// What a person did in an item; the app has checked every value against
/// its column's or field's kind. It reaches the module as the `values` of
/// an `answer` event (the whole answer, with the action taken) or of an
/// `input` event (the one change, while the item stays open), canonical
/// (a decimal as text).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ItemAnswer {
    /// Changed fields of the item's forms, by field id.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
    /// Changed cells of its tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<CellChange>,
    /// What is picked, by the part's id: a table's rows by key, the option
    /// chosen, a diff's side (`left`, `right`), a tab, the objects picked
    /// on a canvas, a chart's row, a drawing's shape.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub chosen: BTreeMap<String, Vec<String>>,
    /// The pointer on a canvas, in an `input` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<Pointer>,
}

/// A colour of the theme, by what it means. A plugin names no colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Ink,
    Muted,
    Accent,
    Ok,
    Warn,
    Error,
    /// The first of two things compared.
    First,
    /// The second of two things compared.
    Second,
}

/// What a shape is. Coordinates are integers in the drawing's own units,
/// x to the right and y up; angles are millidegrees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Geometry {
    Line {
        from: [i64; 2],
        to: [i64; 2],
    },
    Path {
        points: Vec<[i64; 2]>,
        closed: bool,
        filled: bool,
    },
    Circle {
        centre: [i64; 2],
        radius: i64,
        filled: bool,
    },
    Arc {
        centre: [i64; 2],
        radius: i64,
        start: i64,
        sweep: i64,
    },
    /// Text in the app's font, at the app's size for a label.
    Label {
        at: [i64; 2],
        text: String,
    },
}

/// One shape of a drawing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Shape {
    pub draw: Geometry,
    pub role: Role,
    /// With an id the shape can be chosen, and the answer names it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

/// Typed shapes the app draws with its own renderer, in the theme's
/// colours: what a plugin gives where no component shows what it means (a
/// diagram, a waveform, marks over a canvas). Part of an item's data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Drawing {
    /// The box the shapes lie in, from the origin; the app fits it to the
    /// room. Over a canvas both are 0: the units are the design's
    /// nanometres.
    pub width: i64,
    pub height: i64,
    pub shapes: Vec<Shape>,
}

impl Drawing {
    /// The bounds of a drawing; the first problem, in plain words.
    pub fn check(&self) -> Result<(), String> {
        let inside = |v: i64| (-MAX_COORDINATE..=MAX_COORDINATE).contains(&v);
        let point = |p: &[i64; 2]| inside(p[0]) && inside(p[1]);
        if self.width < 0 || self.height < 0 || !inside(self.width) || !inside(self.height) {
            return Err("a drawing's width and height are 0 or more".into());
        }
        if self.shapes.len() > MAX_SHAPES {
            return Err(format!(
                "a drawing has {} shapes, more than {MAX_SHAPES}",
                self.shapes.len()
            ));
        }
        for (n, shape) in self.shapes.iter().enumerate() {
            let ok = match &shape.draw {
                Geometry::Line { from, to } => point(from) && point(to),
                Geometry::Path { points, .. } => {
                    (2..=MAX_SHAPES).contains(&points.len()) && points.iter().all(point)
                }
                Geometry::Circle { centre, radius, .. } => {
                    point(centre) && *radius > 0 && inside(*radius)
                }
                Geometry::Arc {
                    centre,
                    radius,
                    start,
                    sweep,
                } => {
                    point(centre)
                        && *radius > 0
                        && inside(*radius)
                        && (-360_000..=360_000).contains(start)
                        && (-360_000..=360_000).contains(sweep)
                }
                Geometry::Label { at, text } => {
                    point(at) && !text.is_empty() && text.chars().count() <= MAX_LABEL
                }
            };
            if !ok {
                return Err(format!("shape {n} of a drawing is out of bounds"));
            }
            if !shape.id.is_empty() && !id_ok(&shape.id) {
                return Err(format!("shape {n}: use a–z, 0–9, '-' and '_' in its id"));
            }
        }
        Ok(())
    }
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
            ValueKind::State | ValueKind::Evidence | ValueKind::Object | ValueKind::Link
                if column.editable =>
            {
                out.push(problem(
                    format!("{at}/editable"),
                    "a state, a piece of evidence, an object or a link is not edited",
                ));
            }
            ValueKind::Text
            | ValueKind::Number
            | ValueKind::Toggle
            | ValueKind::State
            | ValueKind::Evidence
            | ValueKind::Object
            | ValueKind::Link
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

/// What one arrangement has used so far.
#[derive(Default)]
struct Seen {
    nodes: usize,
    /// Ids of the answering parts.
    parts: Vec<String>,
    /// Ids of every form's fields: an answer names a field by its id alone.
    fields: Vec<String>,
    /// Actions a `button` placed.
    placed: Vec<String>,
}

fn check_parts(
    out: &mut Vec<Problem>,
    at: &str,
    parts: &[Part],
    depth: usize,
    actions: &[Action],
    seen: &mut Seen,
) {
    if parts.is_empty() || parts.len() > MAX_CHILDREN {
        out.push(problem(at, format!("give 1 to {MAX_CHILDREN} parts")));
    }
    for (n, part) in parts.iter().enumerate() {
        let at = format!("{at}/{n}");
        seen.nodes += 1;
        let inner = |out: &mut Vec<Problem>, field: &str, parts: &[Part], seen: &mut Seen| {
            if depth >= MAX_DEPTH {
                out.push(problem(
                    at.as_str(),
                    format!("containers nest at most {MAX_DEPTH} deep"),
                ));
            } else {
                check_parts(
                    out,
                    &format!("{at}/{field}"),
                    parts,
                    depth + 1,
                    actions,
                    seen,
                );
            }
        };
        let answering = |out: &mut Vec<Problem>, id: &str, seen: &mut Seen| {
            if !id_ok(id) {
                out.push(problem(format!("{at}/id"), "use a–z, 0–9, '-' and '_'"));
            } else if seen.parts.iter().any(|p| p == id) {
                out.push(problem(format!("{at}/id"), format!("{id} is used twice")));
            } else {
                seen.parts.push(id.to_owned());
            }
        };
        let pointers: Vec<(&str, &str)> = match part {
            Part::Stack { parts } | Part::Row { parts } => {
                inner(out, "parts", parts, seen);
                Vec::new()
            }
            Part::Grid { columns, parts } => {
                if !(2..=6).contains(columns) {
                    out.push(problem(format!("{at}/columns"), "give 2 to 6 columns"));
                }
                inner(out, "parts", parts, seen);
                Vec::new()
            }
            Part::Tabs { id, tabs } => {
                answering(out, id, seen);
                if tabs.len() < 2 || tabs.len() > MAX_CHILDREN {
                    out.push(problem(
                        format!("{at}/tabs"),
                        format!("give 2 to {MAX_CHILDREN} tabs"),
                    ));
                }
                for (k, tab) in tabs.iter().enumerate() {
                    let tab_at = format!("tabs/{k}");
                    if !id_ok(&tab.id) || tabs[..k].iter().any(|t| t.id == tab.id) {
                        out.push(problem(
                            format!("{at}/{tab_at}/id"),
                            "give each tab its own id of a–z, 0–9, '-' and '_'",
                        ));
                    }
                    text_rule(out, &format!("{at}/{tab_at}/title"), &tab.title, MAX_TITLE);
                    inner(out, &format!("{tab_at}/parts"), &tab.parts, seen);
                }
                Vec::new()
            }
            Part::Section { title, parts, .. } => {
                text_rule(out, &format!("{at}/title"), title, MAX_TITLE);
                inner(out, "parts", parts, seen);
                Vec::new()
            }
            Part::Each { at: data, parts } => {
                inner(out, "parts", parts, seen);
                vec![("at", data.as_str())]
            }
            Part::Text { at: data, .. }
            | Part::Image { at: data }
            | Part::Preview2d { at: data }
            | Part::Preview3d { at: data }
            | Part::Progress { at: data } => vec![("at", data.as_str())],
            Part::Options { id, at: data } | Part::Drawing { id, at: data } => {
                answering(out, id, seen);
                vec![("at", data.as_str())]
            }
            Part::Fields { at: data, fields } => {
                check_columns(out, &format!("{at}/fields"), fields);
                for field in fields {
                    if seen.fields.contains(&field.id) {
                        out.push(problem(
                            format!("{at}/fields"),
                            format!("the field {} is in another form of this item", field.id),
                        ));
                    } else {
                        seen.fields.push(field.id.clone());
                    }
                }
                vec![("at", data.as_str())]
            }
            Part::Table {
                id,
                at: data,
                key,
                columns,
                ..
            } => {
                answering(out, id, seen);
                check_columns(out, &format!("{at}/columns"), columns);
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
            Part::Canvas {
                id,
                at: data,
                overlay_at,
                ..
            } => {
                answering(out, id, seen);
                std::iter::once(("at", data.as_str()))
                    .chain(overlay_at.as_deref().map(|p| ("overlay_at", p)))
                    .collect()
            }
            Part::Pinmap {
                id,
                at: data,
                rows_at,
                key,
            } => {
                answering(out, id, seen);
                if !id_ok(key) {
                    out.push(problem(format!("{at}/key"), "name the rows' key"));
                }
                vec![("at", data.as_str()), ("rows_at", rows_at.as_str())]
            }
            Part::Diff {
                id,
                left_at,
                right_at,
            } => {
                answering(out, id, seen);
                vec![
                    ("left_at", left_at.as_str()),
                    ("right_at", right_at.as_str()),
                ]
            }
            Part::Chart {
                id, at: data, x, y, ..
            } => {
                answering(out, id, seen);
                if !id_ok(x) || y.is_empty() || y.len() > MAX_COLUMNS || !y.iter().all(|c| id_ok(c))
                {
                    out.push(problem(
                        at.as_str(),
                        format!("name the x column and 1 to {MAX_COLUMNS} y columns"),
                    ));
                }
                vec![("at", data.as_str())]
            }
            Part::Button { action } => {
                if !actions.iter().any(|a| &a.id == action) {
                    out.push(problem(
                        format!("{at}/action"),
                        format!("{action} is not one of the item's actions"),
                    ));
                } else if seen.placed.contains(action) {
                    out.push(problem(
                        format!("{at}/action"),
                        format!("{action} is placed twice"),
                    ));
                } else {
                    seen.placed.push(action.clone());
                }
                Vec::new()
            }
            Part::Ledger | Part::Separator => Vec::new(),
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
}

impl ItemLayout {
    /// Read and check a layout's text; `origin` names it in errors.
    /// Unknown components and fields are refused by name.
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
        // Each arrangement by itself: the window's may name the same ids.
        for (field, parts) in [("/parts", &self.parts), ("/large", &self.large)] {
            if field == "/large" && parts.is_empty() {
                continue;
            }
            let mut seen = Seen::default();
            check_parts(&mut out, field, parts, 1, &self.actions, &mut seen);
            if seen.nodes > MAX_NODES {
                out.push(problem(
                    field,
                    format!("{} parts in all, more than {MAX_NODES}", seen.nodes),
                ));
            }
        }
        if out.is_empty() { Ok(()) } else { Err(out) }
    }
}

/// A value as an item shows it, in the window and in its text form: text
/// as it is, a number in its decimal form, a toggle as `on` or `off`, an
/// evidence object as where it is ("p.26 Table 2-3 · esp32-s31.pdf").
pub fn shown(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "on".into(),
        Value::Bool(false) => "off".into(),
        Value::Number(n) => n.to_string(),
        Value::Object(o) if o.contains_key("quote") || o.contains_key("page") => {
            evidence_line(value)
        }
        other => other.to_string(),
    }
}

/// Where an evidence object is: its page and location, then the document
/// (the wire's `reference`): "p.26 Table 2-3 · esp32-s31.pdf".
pub fn evidence_line(evidence: &Value) -> String {
    let page = match &evidence["page"] {
        Value::Number(n) if n.as_u64() != Some(0) => format!("p.{n}"),
        Value::String(s) if !s.is_empty() => format!("p.{s}"),
        _ => String::new(),
    };
    let text = |key: &str| evidence[key].as_str().unwrap_or_default();
    let join = |parts: &[&str], by: &str| {
        parts
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(by)
    };
    let place = join(&[page.as_str(), text("location")], " ");
    join(&[place.as_str(), text("reference")], " \u{b7} ")
}

/// A row's state as it reads: `✓ ok`, `? check`, `○ open`.
pub fn state_word(value: &Value) -> String {
    match value.as_str() {
        Some("ok") => "\u{2713} ok".into(),
        Some("check") => "? check".into(),
        Some("open") => "\u{25cb} open".into(),
        _ => shown(value),
    }
}

/// A component's name as a layout writes it (`"table"`).
pub fn name_of(part: &Part) -> &'static str {
    match part {
        Part::Stack { .. } => "stack",
        Part::Row { .. } => "row",
        Part::Grid { .. } => "grid",
        Part::Tabs { .. } => "tabs",
        Part::Section { .. } => "section",
        Part::Each { .. } => "each",
        Part::Text { .. } => "text",
        Part::Fields { .. } => "fields",
        Part::Table { .. } => "table",
        Part::Options { .. } => "options",
        Part::Excerpt { .. } => "excerpt",
        Part::Image { .. } => "image",
        Part::Preview2d { .. } => "preview2d",
        Part::Preview3d { .. } => "preview3d",
        Part::Canvas { .. } => "canvas",
        Part::Pinmap { .. } => "pinmap",
        Part::Diff { .. } => "diff",
        Part::Chart { .. } => "chart",
        Part::Drawing { .. } => "drawing",
        Part::Progress { .. } => "progress",
        Part::Ledger => "ledger",
        Part::Button { .. } => "button",
        Part::Separator => "separator",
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
                {"part": "table", "id": "pins", "at": "/rows", "key": "number", "select": "many",
                 "columns": [
                    {"id": "number", "title": "№", "kind": "text"},
                    {"id": "name", "title": "Name", "kind": "text"},
                    {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
                     "options": ["input", "output", "bidirectional"]},
                    {"id": "source", "title": "Source", "kind": "evidence"},
                    {"id": "state", "title": "State", "kind": "state"}]},
                {"part": "row", "parts": [
                    {"part": "pinmap", "id": "map", "at": "/package", "rows_at": "/rows",
                     "key": "number"},
                    {"part": "excerpt", "at": "/open/source", "value_at": "/open/direction"}]}],
            "large": [
                {"part": "row", "parts": [
                    {"part": "stack", "parts": [
                        {"part": "table", "id": "pins", "at": "/rows", "key": "number",
                         "select": "many", "columns": [
                            {"id": "number", "title": "№", "kind": "text"},
                            {"id": "direction", "title": "Dir", "kind": "choice",
                             "editable": true, "options": ["input", "output"]}]},
                        {"part": "button", "action": "confirm"}]},
                    {"part": "tabs", "id": "side", "tabs": [
                        {"id": "page", "title": "Datasheet", "parts": [
                            {"part": "excerpt", "at": "/open/source"}]},
                        {"id": "package", "title": "Package", "parts": [
                            {"part": "canvas", "id": "footprint", "at": "/footprint",
                             "overlay_at": "/marks", "select": "one"},
                            {"part": "preview3d", "at": "/body"}]},
                        {"id": "counts", "title": "Counts", "parts": [
                            {"part": "chart", "id": "by-state", "at": "/counts", "kind": "bar",
                             "x": "state", "y": ["pins"]}]}]}]}],
            "actions": [{"id": "confirm", "title": "Confirm the open rows"},
                        {"id": "continue", "title": "Continue", "primary": true}]})
    }

    #[test]
    fn a_layout_is_a_tree_of_components_bound_to_data_by_pointers() -> Fallible {
        let layout = ItemLayout::parse(&pins().to_string(), "pins")?;
        assert_eq!(layout.parts.len(), 2);
        let Part::Table {
            columns, select, ..
        } = &layout.parts[0]
        else {
            return Err("a table first".into());
        };
        assert_eq!(*select, Select::Many);
        assert!(columns[2].editable && !columns[4].editable);
        // The window has its own arrangement of the same data, nested.
        let Some(Part::Row { parts }) = layout.large.first() else {
            return Err("the window's arrangement is a row".into());
        };
        assert!(matches!(&parts[1], Part::Tabs { tabs, .. } if tabs.len() == 3));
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
        // A component the app does not have: no markup, no code.
        let html = refused(&|v| v["parts"][0] = json!({"part": "html", "at": "/body"}));
        assert!(html.contains("html") && html.contains("table"), "{html}");
        for (edit, at) in [
            (json!(["parts", 0, "key", "pad"]), "/parts/0/key"),
            (json!(["parts", 0, "at", "rows"]), "/parts/0/at"),
            (
                json!(["parts", 0, "columns", 4, "editable", true]),
                "/parts/0/columns/4/editable",
            ),
            // A link is never edited.
            (
                json!(["parts", 0, "columns", 3, {"id": "source", "title": "Source", "kind": "link", "editable": true}]),
                "/parts/0/columns/3/editable",
            ),
            (
                json!(["parts", 0, "columns", 2, "options", ["input"]]),
                "/parts/0/columns/2/options",
            ),
            (
                json!(["parts", 0, "columns", 1, "id", "number"]),
                "/parts/0/columns/1/id",
            ),
            // Two parts of one arrangement answer under one id.
            (
                json!(["parts", 1, "parts", 0, "id", "pins"]),
                "/parts/1/parts/0/id",
            ),
            // A button for an action the item does not have.
            (
                json!(["large", 0, "parts", 0, "parts", 1, "action", "publish"]),
                "/large/0/parts/0/parts/1/action",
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
    fn containers_nest_to_a_bound() {
        let nested = |levels: usize| {
            let mut part = json!({"part": "separator"});
            for _ in 0..levels {
                part = json!({"part": "stack", "parts": [part]});
            }
            let layout = json!({"format": 1, "name": "deep", "title": "Deep", "parts": [part]});
            ItemLayout::parse(&layout.to_string(), "deep")
        };
        assert!(nested(MAX_DEPTH - 1).is_ok());
        let why = nested(MAX_DEPTH).err().unwrap_or_default();
        assert!(why.contains("nest at most"), "{why}");
    }

    #[test]
    fn an_answer_is_typed_changes_and_choices_by_part() -> Fallible {
        let answer: ItemAnswer = serde_json::from_value(json!({
            "cells": [{"part": "pins", "row": "15", "column": "direction",
                       "value": "bidirectional"}],
            "chosen": {"pins": ["15", "60"], "side": ["package"]}}))?;
        assert_eq!(answer.cells[0].row, "15");
        assert_eq!(answer.chosen["side"], ["package"]);
        assert!(answer.fields.is_empty() && answer.pointer.is_none());
        // What a canvas with `pointer` sends while it stays open.
        let input: ItemAnswer = serde_json::from_value(json!({
            "pointer": {"part": "footprint", "phase": "drag", "at": [1250000, -400000],
                        "hit": ["pad:7"], "keys": ["shift"]}}))?;
        assert_eq!(input.pointer.map(|p| p.phase), Some(Phase::Drag));
        assert!(serde_json::from_value::<ItemAnswer>(json!({"html": "<b>"})).is_err());
        Ok(())
    }

    #[test]
    fn a_drawing_is_typed_shapes_in_the_theme_s_roles() -> Fallible {
        let drawing: Drawing = serde_json::from_value(json!({
            "width": 1000, "height": 400, "shapes": [
                {"draw": {"path": {"points": [[0, 0], [250, 300], [500, 0]], "closed": false,
                                   "filled": false}}, "role": "accent"},
                {"draw": {"circle": {"centre": [250, 300], "radius": 12, "filled": true}},
                 "role": "warn", "id": "peak"},
                {"draw": {"label": {"at": [260, 320], "text": "3.3 V"}}, "role": "ink"}]}))?;
        drawing.check()?;
        assert_eq!(drawing.shapes[1].id, "peak");
        // No colour, no font, no markup: only what the type names.
        for bad in [
            json!({"draw": {"label": {"at": [0, 0], "text": "x"}}, "role": "#ff0000"}),
            json!({"draw": {"label": {"at": [0, 0], "text": "x", "font": "Comic"}},
                   "role": "ink"}),
            json!({"draw": {"html": "<b>"}, "role": "ink"}),
        ] {
            assert!(serde_json::from_value::<Shape>(bad).is_err());
        }
        let mut far = drawing.clone();
        far.shapes[1].draw = Geometry::Circle {
            centre: [0, 0],
            radius: 0,
            filled: false,
        };
        assert!(far.check().is_err());
        Ok(())
    }
}
