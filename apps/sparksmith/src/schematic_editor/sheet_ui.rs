//! The active sheet and what the canvas draws and picks on it besides
//! symbols and wires: the page frame and title block, labels and power
//! ports, sheet symbols with their pins, and notes, lines and rectangles,
//! all as core resolves them (`schematic::scene`). Also the label, power,
//! sheet-symbol and drawing tools' clicks, and the gestures on those
//! objects. Every edit is one typed `SchematicCommand`
//! (docs/schematic-capture.md).
use super::{SchematicEditor, Tool, sheet_nm};
use crate::symbol_view::{self, View};
use egui::{Color32, Painter, Stroke};
use sparksmith_core::geometry::Bounds;
use sparksmith_core::library::{Rotation, TextMetric};
use sparksmith_core::schematic::scene::{self, Drawing};
use sparksmith_core::schematic::{self, SchematicCommand, WireTarget};
use sparksmith_core::units::{Nm, PointNm};
use sparksmith_core::{
    BusEntryId, BusId, BusKind, Engine, Id, LabelKind, Operation, Point, PortShape, PowerStyle,
    Project, SheetId, SheetItem, WireEnd,
};
use sparksmith_ui::theme::Tokens;

/// A selectable sheet object other than a symbol occurrence or a wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Item {
    Label(Id),
    SheetSymbol(Id),
    SheetPin(Id),
    Drawing(Id),
    /// A bus spine with its name badge (Beta.2 QA BUG-S2-04).
    Bus(BusId),
    /// A 45-degree bus entry with its member name.
    BusEntry(BusEntryId),
}

/// Which label the label tools put down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum LabelTool {
    Local,
    Global,
    Hierarchical,
    Power,
}

impl LabelTool {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Local => "Net label",
            Self::Global => "Global label",
            Self::Hierarchical => "Hierarchical label",
            Self::Power => "Power port",
        }
    }
}

/// Which furniture the drawing tools add.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DrawTool {
    Note,
    Line,
    Rect,
}

/// What the tools put down next: the tool cards edit it.
#[derive(Clone, Debug)]
pub(super) struct Drafts {
    pub label: String,
    pub global: String,
    pub global_shape: PortShape,
    pub hierarchical: String,
    pub hierarchical_shape: PortShape,
    pub power: String,
    pub power_style: PowerStyle,
    /// The style was chosen by hand: a new name keeps it.
    pub power_style_chosen: bool,
    /// The name of the sheet a new sheet symbol creates; empty for "Sheet n".
    pub sheet_name: String,
    pub child: Option<SheetId>,
    pub note: String,
    pub note_height: f64,
    /// Bus specification for `Tool::Bus` (e.g. `DATA[0..7]` or `SPI1`).
    pub bus_spec: String,
    /// Next member tapped by `Tool::BusEntry` (auto-increments after each placement).
    pub bus_entry_member: String,
    /// Last bus targeted by `Tool::BusEntry`.
    pub bus_entry_bus: Option<BusId>,
    /// 45-degree stub offset for `Tool::BusEntry`, mm.
    pub bus_entry_delta_mm: Point,
}

impl Default for Drafts {
    fn default() -> Self {
        Self {
            label: "NET".into(),
            global: "SIGNAL".into(),
            global_shape: PortShape::Bidirectional,
            hierarchical: "PORT".into(),
            hierarchical_shape: PortShape::Bidirectional,
            power: "GND".into(),
            power_style: PowerStyle::Ground,
            power_style_chosen: false,
            sheet_name: String::new(),
            child: None,
            note: "Note".into(),
            note_height: 2.5,
            bus_spec: "DATA[0..7]".into(),
            bus_entry_member: "DATA[0]".into(),
            bus_entry_bus: None,
            bus_entry_delta_mm: [2.54, 2.54],
        }
    }
}

impl Drafts {
    /// Parse `bus_spec` into a [`BusKind`] and optional display label.
    pub(super) fn bus_kind(&self, project: &Project) -> Option<(BusKind, Option<String>)> {
        let trimmed = self.bus_spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(kind) = sparksmith_core::nets::bus::infer_bus_kind(trimmed, &project.harnesses)
        {
            return Some((kind, Some(trimmed.to_owned())));
        }
        if sparksmith_core::nets::bus::valid_ident(trimmed) {
            return Some((
                BusKind::Harness {
                    name: trimmed.to_owned(),
                },
                Some(trimmed.to_owned()),
            ));
        }
        None
    }
    /// The label a label tool puts down: name and kind.
    pub(super) fn label(&self, tool: LabelTool) -> (String, LabelKind) {
        match tool {
            LabelTool::Local => (self.label.trim().to_owned(), LabelKind::Local),
            LabelTool::Global => (
                self.global.trim().to_owned(),
                LabelKind::Global {
                    shape: self.global_shape,
                },
            ),
            LabelTool::Hierarchical => (
                self.hierarchical.trim().to_owned(),
                LabelKind::Hierarchical {
                    shape: self.hierarchical_shape,
                },
            ),
            LabelTool::Power => (
                self.power.trim().to_owned(),
                LabelKind::Power {
                    style: self.power_style,
                },
            ),
        }
    }
}

/// The default size of a clicked sheet symbol, mm.
pub(super) const SHEET_SYMBOL_MM: Point = [30.0, 20.0];

/// What the active sheet draws besides symbols and wires, resolved once per
/// revision and sheet.
#[derive(Clone, Debug, Default)]
pub(super) struct SceneCache {
    pub revision: u64,
    /// The title block's project name: a first save gives one without a
    /// revision.
    pub name: String,
    pub sheet: SheetId,
    pub frame: Drawing,
    /// The page, x ∈ [0, w], y ∈ [−h, 0].
    pub page: Option<Bounds>,
    pub items: Vec<(Item, Drawing)>,
}

/// Where an item's drag anchor sits: a label's point, a symbol's top-left
/// corner, a note's anchor, a line's start or a rectangle's corner.
pub(super) fn anchor(project: &Project, item: Item) -> Option<Point> {
    match item {
        Item::Label(id) => project
            .label(id)
            .map(|l| schematic::labels::anchor(project, l)),
        Item::SheetSymbol(id) => project.sheet_symbol(id).map(|s| s.position_mm()),
        Item::SheetPin(id) => project.sheet_pin(id).map(|(s, p)| s.pin_position(p)),
        Item::Drawing(id) => project.drawing(id).map(|d| match &d.item {
            SheetItem::Text { at, .. } => at.to_mm_f64(),
            SheetItem::Line { from, .. } => from.to_mm_f64(),
            SheetItem::Rect { min, .. } => min.to_mm_f64(),
        }),
        Item::Bus(id) => project
            .bus(id)
            .and_then(|b| b.points.first())
            .map(|p| p.to_mm_f64()),
        Item::BusEntry(id) => project.bus_entry(id).map(|e| e.at.to_mm_f64()),
    }
}

/// The sheet an item lies on.
pub(super) fn item_sheet(project: &Project, item: Item) -> Option<SheetId> {
    match item {
        Item::Label(id) => project.label(id).map(|l| l.sheet),
        Item::SheetSymbol(id) => project.sheet_symbol(id).map(|s| s.sheet),
        Item::SheetPin(id) => project.sheet_pin(id).map(|(s, _)| s.sheet),
        Item::Drawing(id) => project.drawing(id).map(|d| d.sheet),
        Item::Bus(id) => project.bus(id).map(|b| b.sheet),
        Item::BusEntry(id) => project.bus_entry(id).map(|e| e.sheet),
    }
}

/// The one command that moves `item` so its anchor lands on `to`; `None`
/// for a sheet pin (its offset is edited in its card) and for a bus or bus
/// entry, which no command moves.
pub(super) fn moved(project: &Project, item: Item, to: Point) -> Option<Operation> {
    let command = match item {
        Item::Label(label) => SchematicCommand::MoveLabel {
            label,
            position: sheet_nm(to)?,
        },
        Item::SheetSymbol(symbol) => SchematicCommand::MoveSheetSymbol {
            symbol,
            position: sheet_nm(to)?,
        },
        Item::SheetPin(_) | Item::Bus(_) | Item::BusEntry(_) => return None,
        Item::Drawing(drawing) => {
            let item = &project.drawing(drawing)?.item;
            let from = anchor(project, Item::Drawing(drawing))?;
            let d = [to[0] - from[0], to[1] - from[1]];
            let shift = |p: PointNm| {
                let p = p.to_mm_f64();
                sheet_nm([p[0] + d[0], p[1] + d[1]])
            };
            let item = match item.clone() {
                SheetItem::Text {
                    at,
                    text,
                    height_nm,
                    rotation,
                } => SheetItem::Text {
                    at: shift(at)?,
                    text,
                    height_nm,
                    rotation,
                },
                SheetItem::Line { from, to } => SheetItem::Line {
                    from: shift(from)?,
                    to: shift(to)?,
                },
                SheetItem::Rect { min, max } => SheetItem::Rect {
                    min: shift(min)?,
                    max: shift(max)?,
                },
            };
            SchematicCommand::EditDrawing { drawing, item }
        }
    };
    Some(Operation::Schematic(command))
}

/// The one command that removes `item`.
pub(super) fn removed(item: Item) -> Operation {
    Operation::Schematic(match item {
        Item::Label(label) => SchematicCommand::RemoveLabel { label },
        Item::SheetSymbol(symbol) => SchematicCommand::RemoveSheetSymbol { symbol },
        Item::SheetPin(pin) => SchematicCommand::RemoveSheetPin { pin },
        Item::Drawing(drawing) => SchematicCommand::RemoveDrawing { drawing },
        Item::Bus(bus) => SchematicCommand::RemoveBus { bus },
        Item::BusEntry(entry) => SchematicCommand::RemoveBusEntry { entry },
    })
}

/// Paint one resolved drawing.
pub(super) fn paint_drawing(painter: &Painter, view: View, drawing: &Drawing, ink: Color32) {
    for stroke in &drawing.strokes {
        let width = (stroke.width as f32 * view.scale).max(1.0);
        symbol_view::paint_shape(
            painter,
            view,
            &stroke.shape,
            stroke.filled.then_some(ink),
            Some(Stroke::new(width, ink)),
        );
    }
    for text in &drawing.texts {
        symbol_view::paint_text(painter, view, text, ink);
    }
}

/// Paint a bus or bus entry: the spine keeps a thick stroke at any zoom.
fn paint_bus(painter: &Painter, view: View, drawing: &Drawing, ink: Color32) {
    for stroke in &drawing.strokes {
        let min_px = if stroke.width >= scene::BUS_MM * 0.9 {
            3.0
        } else {
            1.25
        };
        let width = (stroke.width as f32 * view.scale).max(min_px);
        symbol_view::paint_shape(
            painter,
            view,
            &stroke.shape,
            stroke.filled.then_some(ink),
            Some(Stroke::new(width, ink)),
        );
    }
    for text in &drawing.texts {
        symbol_view::paint_text(painter, view, text, ink);
    }
}

type LabelPlace = (
    Item,
    SheetId,
    Point,
    Option<sparksmith_core::model::sheet::SheetPath>,
);

impl SchematicEditor {
    pub(crate) fn set_path(&mut self, path: Option<sparksmith_core::model::sheet::SheetPath>) {
        if self.path != path {
            self.path = path;
            self.nets_revision = None;
            self.scene = None;
        }
    }

    pub(super) fn open_symbol(&mut self, symbol: Id, project: &Project) {
        let Some(s) = project.sheet_symbol(symbol) else {
            return;
        };
        let parent = self
            .path
            .clone()
            .unwrap_or_else(|| sparksmith_core::model::sheet::SheetPath::root(s.sheet));
        let path = parent.child(symbol);
        self.show_sheet(s.child, project);
        self.set_path(project.sheet_use(&path).map(|u| u.path.clone()));
    }

    pub(crate) fn active_path(&self) -> Option<&sparksmith_core::model::sheet::SheetPath> {
        self.path.as_ref()
    }

    /// The sheet the canvas shows.
    pub fn active_sheet(&self) -> SheetId {
        self.sheet
    }

    /// Show `sheet` on the canvas (the Browser, a jump, Open sheet). The
    /// selection is released. A sheet shown before comes back with the pan
    /// and zoom it was left with; one shown for the first time is fitted.
    pub fn show_sheet(&mut self, sheet: SheetId, project: &Project) {
        if project.sheet(sheet).is_none() {
            return;
        }
        if self.sheet != sheet {
            self.select(None, None, project);
            self.wire = None;
            self.draw_from = None;
            self.keep_sheet_view();
            match self.sheet_views.get(&sheet) {
                Some(&(pan, scale)) => {
                    self.pan = pan;
                    self.scale = scale;
                    self.fit_requested = false;
                }
                None => self.fit_requested = true,
            }
        }
        self.sheet = sheet;
        self.set_path(
            project
                .sheets
                .uses
                .iter()
                .find(|u| u.definition == sheet)
                .map(|u| u.path.clone()),
        );
    }

    /// Another document replaced the last one (opened, recovered or new):
    /// start on its first page with nothing selected and the page framed.
    /// The frame waits for the next canvas frame, whenever Schematic shows.
    /// Only what is named here is kept; everything else, a field added
    /// later too, is the old document's and goes with it.
    pub fn document_opened(&mut self, project: &Project) {
        let mut old = std::mem::take(self);
        old.palette.document_opened();
        *self = Self {
            trackpad: old.trackpad,
            label_kind: old.label_kind,
            wire_flipped: old.wire_flipped,
            wire_arc: old.wire_arc,
            wire_radius: old.wire_radius,
            // A copy is for any project: its paste checks every library
            // revision it names.
            clipboard: old.clipboard,
            view: old.view,
            clear: old.clear,
            palette: old.palette,
            // The window's one report follows the open document itself.
            reports: old.reports,
            sheet: project.sheets.first(),
            fit_requested: true,
            ..Self::default()
        };
    }

    /// Keep the shown sheet's pan and zoom for when it is shown again.
    fn keep_sheet_view(&mut self) {
        self.sheet_views.insert(self.sheet, (self.pan, self.scale));
    }

    /// Switch to `sheet` without fitting (a located object frames itself).
    pub(super) fn switch_sheet(&mut self, sheet: Option<SheetId>, project: &Project) {
        if let Some(sheet) = sheet.filter(|s| project.sheet(*s).is_some()) {
            if self.sheet != sheet {
                self.keep_sheet_view();
                self.set_path(
                    project
                        .sheets
                        .uses
                        .iter()
                        .find(|u| u.definition == sheet)
                        .map(|u| u.path.clone()),
                );
                self.wire = None;
                self.draw_from = None;
            }
            self.sheet = sheet;
        }
    }

    /// Resolve what the active sheet draws besides symbols and wires, once
    /// per revision and sheet. A deleted active sheet falls back to the
    /// first page.
    pub(super) fn refresh_scene(&mut self, engine: &Engine) {
        let project = engine.project();
        if project.sheet(self.sheet).is_none() {
            self.sheet = project.sheets.first();
        }
        if self.scene.as_ref().is_some_and(|s| {
            s.revision == engine.revision() && s.sheet == self.sheet && s.name == project.name
        }) {
            return;
        }
        let sheet = self.sheet;
        let mut items = Vec::new();
        for d in project.drawings.iter().filter(|d| d.sheet == sheet) {
            items.push((Item::Drawing(d.id), scene::item(&d.item)));
        }
        for s in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
            items.push((
                Item::SheetSymbol(s.id),
                scene::sheet_symbol_in(project, s, self.path.as_ref()),
            ));
        }
        for (id, drawing) in scene::sheet_labels(project, sheet) {
            items.push((Item::Label(id), drawing));
        }
        for bus in project.buses.iter().filter(|b| b.sheet == sheet) {
            items.push((Item::Bus(bus.id), scene::bus(bus)));
        }
        for entry in project.bus_entries.iter().filter(|e| e.sheet == sheet) {
            items.push((Item::BusEntry(entry.id), scene::bus_entry(entry)));
        }
        let page = project.sheet(sheet).map(|s| {
            let [w, h] = s.size_mm();
            let [x, y] = s.top_left();
            Bounds::point([x, y]).including([x + w, y - h])
        });
        self.scene = Some(SceneCache {
            revision: engine.revision(),
            name: project.name.clone(),
            sheet,
            frame: scene::frame_in(project, sheet, self.path.as_ref()),
            page,
            items,
        });
    }

    /// The selected item, if it still exists.
    pub(super) fn selected_item(&self, project: &Project) -> Option<Item> {
        self.item.filter(|i| anchor(project, *i).is_some())
    }

    /// Select one sheet object, releasing any instance or wire.
    pub(super) fn select_item(&mut self, item: Option<Item>, project: &Project) {
        self.select(None, None, project);
        self.item = item;
        self.refused = None;
    }

    /// The topmost item drawn within `tol` mm of `p` on the active sheet:
    /// sheet pins first, then labels, then symbols and furniture.
    pub(super) fn item_at(&self, project: &Project, p: Point, tol: f64) -> Option<Item> {
        let scene = self.scene.as_ref()?;
        let m = TextMetric::default();
        for symbol in project
            .sheet_symbols
            .iter()
            .filter(|s| s.sheet == self.sheet)
        {
            for pin in &symbol.pins {
                let at = symbol.pin_position(pin);
                if (at[0] - p[0]).hypot(at[1] - p[1]) <= tol.max(1.0) {
                    return Some(Item::SheetPin(pin.id));
                }
            }
        }
        let hit = |want: fn(&Item) -> bool| {
            scene
                .items
                .iter()
                .rev()
                .filter(|(i, _)| want(i))
                .find(|(_, d)| d.hit(p, tol, m))
                .map(|(i, _)| *i)
        };
        hit(|i| matches!(i, Item::Label(_)))
            .or_else(|| hit(|i| !matches!(i, Item::Label(_))))
            .or_else(|| {
                // Inside a sheet symbol's box counts as on it.
                project
                    .sheet_symbols
                    .iter()
                    .filter(|s| s.sheet == self.sheet)
                    .find(|s| {
                        let ([x, y], [w, h]) = (s.position_mm(), s.size_mm());
                        p[0] >= x && p[0] <= x + w && p[1] <= y && p[1] >= y - h
                    })
                    .map(|s| Item::SheetSymbol(s.id))
            })
    }

    /// The wire target a label drawn under `p` stands for, with its sheet
    /// position. A label placing itself on a pin stands for that pin, so a
    /// new wire leaves it on its pin (a second wire on the label itself
    /// would end its self-placing).
    pub(super) fn label_target_at(
        &self,
        project: &Project,
        p: Point,
        tol: f64,
    ) -> Option<(WireTarget, Point)> {
        let scene = self.scene.as_ref()?;
        let m = TextMetric::default();
        let id = scene
            .items
            .iter()
            .rev()
            .find_map(|(item, drawing)| match item {
                Item::Label(id) if drawing.hit(p, tol, m) => Some(*id),
                _ => None,
            })?;
        let label = project.label(id)?;
        let target = match schematic::labels::attached_pin(project, label) {
            Some(pin) => WireTarget::Terminal(pin),
            None => WireTarget::from(WireEnd::label(id)),
        };
        Some((target, super::target_position(project, target)?))
    }

    /// The labels and sheet pins of the active sheet as wire targets, with
    /// their sheet positions.
    pub(super) fn point_targets(&self, project: &Project) -> Vec<(WireTarget, Point)> {
        let labels = project
            .labels
            .iter()
            .filter(|l| l.sheet == self.sheet)
            .map(|l| {
                (
                    WireTarget::from(WireEnd::label(l.id)),
                    schematic::labels::anchor(project, l),
                )
            });
        let pins = project
            .sheet_symbols
            .iter()
            .filter(|s| s.sheet == self.sheet)
            .flat_map(|s| {
                s.pins.iter().map(move |p| {
                    (
                        WireTarget::from(WireEnd::sheet_pin(p.id)),
                        s.pin_position(p),
                    )
                })
            });
        labels.chain(pins).collect()
    }

    /// Paint the page frame, then labels, sheet symbols and furniture. The
    /// selected item, and labels and pins on `net`, take the accent; a
    /// dragged item is drawn at its preview.
    pub(super) fn paint_scene(&self, painter: &Painter, view: View, project: &Project) {
        let t = Tokens::get();
        let Some(scene) = self.scene.as_ref() else {
            return;
        };
        paint_drawing(painter, view, &scene.frame, t.text_dim.gamma_multiply(0.7));
        let net = self.highlighted_net();
        for (item, drawing) in &scene.items {
            let on_net = net.is_some_and(|n| match item {
                Item::Label(id) => self.point_nets.get(&WireEnd::label(*id)) == Some(&n),
                _ => false,
            });
            let selected = self.item == Some(*item)
                || self.group.contains_item(*item)
                || matches!((self.item, item), (Some(Item::SheetPin(pin)), Item::SheetSymbol(s))
                    if project.sheet_pin(pin).is_some_and(|(sym, _)| sym.id == *s));
            let ink = if selected || on_net { t.accent } else { t.text };
            let delta = self
                .item_preview
                .filter(|(i, _)| i == item)
                .and_then(|(i, to)| {
                    let from = anchor(project, i)?;
                    Some([to[0] - from[0], to[1] - from[1]])
                })
                .or_else(|| self.group_item_delta(*item))
                .or_else(|| self.block_item_delta(*item));
            let view = match delta {
                Some(d) => View {
                    origin: view.screen(d),
                    scale: view.scale,
                },
                None => view,
            };
            match item {
                // Buses draw as conductors, like wires, in the accent only
                // when selected (Beta.2 QA BUG-S2-04).
                Item::Bus(_) | Item::BusEntry(_) => {
                    let ink = if selected { t.accent } else { t.form_success };
                    paint_bus(painter, view, drawing, ink);
                }
                _ => paint_drawing(painter, view, drawing, ink),
            }
        }
    }

    /// The net the canvas highlights: the one being wired from, the
    /// selected wire's, or the selected label's or sheet pin's.
    pub(super) fn highlighted_net(&self) -> Option<Id> {
        match self.item {
            Some(Item::Label(id)) => self.point_nets.get(&WireEnd::label(id)).copied(),
            Some(Item::SheetPin(id)) => self.point_nets.get(&WireEnd::sheet_pin(id)).copied(),
            _ => self
                .selected_wire
                .and_then(|id| self.wire_nets.get(&id).copied()),
        }
    }

    /// Find the nearest bus on the active sheet within `tol_mm` of `at`, or
    /// fall back to the last targeted bus on this sheet.
    pub(super) fn bus_at<'a>(
        &self,
        project: &'a Project,
        at: Point,
        tol_mm: f64,
    ) -> Option<&'a sparksmith_core::Bus> {
        let at_nm = sheet_nm(at)?;
        let p = [at_nm.x_nm.get(), at_nm.y_nm.get()];
        let tol_nm = Nm::from_mm_f64_rounded(tol_mm).ok()?.get().max(1);
        project
            .buses
            .iter()
            .filter(|b| b.sheet == self.sheet)
            .find(|b| {
                b.points.windows(2).any(|w| {
                    sparksmith_core::nets::bus::point_near_segment_nm(
                        p,
                        [w[0].x_nm.get(), w[0].y_nm.get()],
                        [w[1].x_nm.get(), w[1].y_nm.get()],
                        tol_nm,
                    )
                })
            })
            .or_else(|| {
                self.drafts
                    .bus_entry_bus
                    .and_then(|id| project.bus(id))
                    .filter(|b| b.sheet == self.sheet)
            })
    }

    /// Click handler for `Tool::Bus`: two clicks place a bus spine from start to end.
    pub(super) fn bus_tool_click(&mut self, project: &Project, at: Point) -> Option<Operation> {
        match self.draw_from.take() {
            None => {
                self.draw_from = Some(at);
                None
            }
            Some(from) if from == at => {
                self.draw_from = Some(from);
                None
            }
            Some(from) => {
                let (kind, label) = self.drafts.bus_kind(project)?;
                // Off-axis ends get one elbow, horizontal first, as a wire
                // bends (Beta.2 QA BUG-S2-05).
                let mut points = vec![sheet_nm(from)?];
                if from[0] != at[0] && from[1] != at[1] {
                    points.push(sheet_nm([at[0], from[1]])?);
                }
                points.push(sheet_nm(at)?);
                if let Some(members) = sparksmith_core::nets::bus::expand_bus_kind(
                    &kind,
                    label.as_deref(),
                    &project.harnesses,
                ) && let Some(first) = members.first()
                {
                    self.drafts.bus_entry_member = first.clone();
                }
                Some(Operation::Schematic(SchematicCommand::AddBus {
                    sheet: Some(self.sheet),
                    points,
                    label,
                    kind,
                }))
            }
        }
    }

    /// Click handler for `Tool::BusEntry`: places a 45-degree entry tapping the
    /// current member on the clicked bus spine and auto-increments the next primed member.
    pub(super) fn bus_entry_click(&mut self, project: &Project, at: Point) -> Option<Operation> {
        let bus = self.bus_at(project, at, 5.0)?;
        let spine = sheet_nm(at)?;
        let delta = sheet_nm(self.drafts.bus_entry_delta_mm)?;
        let entry_at = PointNm {
            x_nm: Nm::new(spine.x_nm.get() - delta.x_nm.get()).ok()?,
            y_nm: Nm::new(spine.y_nm.get() - delta.y_nm.get()).ok()?,
        };
        let member = sparksmith_core::nets::bus::resolve_bus_member(
            &bus.kind,
            bus.label.as_deref(),
            &self.drafts.bus_entry_member,
            &project.harnesses,
        )
        .or_else(|| {
            sparksmith_core::nets::bus::expand_bus_kind(
                &bus.kind,
                bus.label.as_deref(),
                &project.harnesses,
            )
            .and_then(|mut m| (!m.is_empty()).then(|| m.remove(0)))
        })
        .unwrap_or_else(|| self.drafts.bus_entry_member.trim().to_owned());
        if member.is_empty() {
            return None;
        }
        self.drafts.bus_entry_bus = Some(bus.id);
        self.drafts.bus_entry_member =
            sparksmith_core::nets::bus::next_member_name(&member, bus, &project.harnesses);
        Some(Operation::Schematic(SchematicCommand::AddBusEntry {
            bus: bus.id,
            at: entry_at,
            delta,
            member,
        }))
    }

    /// A click of a placing tool at sheet point `at` (snapped), landing on
    /// `target` when the pointer is over a pin, junction, label, sheet pin
    /// or wire: the one command it issues.
    pub(super) fn tool_click(
        &mut self,
        at: Point,
        target: Option<(WireTarget, Point)>,
    ) -> Option<Operation> {
        let sheet = Some(self.sheet);
        match self.tool {
            Tool::Label(tool) => {
                let (name, kind) = self.drafts.label(tool);
                // The tool card marks an invalid name; nothing is placed.
                if !sparksmith_core::nets::name_valid(&name) {
                    return None;
                }
                let (position, attach) = match target {
                    Some((target, p)) => (p, Some(target)),
                    None => (at, None),
                };
                Some(Operation::Schematic(SchematicCommand::PlaceLabel {
                    sheet,
                    name,
                    kind,
                    position: sheet_nm(position)?,
                    rotation: Rotation::R0,
                    attach,
                }))
            }
            Tool::SheetSymbol => {
                let name = self.drafts.sheet_name.trim();
                Some(Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
                    sheet,
                    child: self.drafts.child,
                    name: (!name.is_empty()).then(|| name.to_owned()),
                    position: sheet_nm(at)?,
                    size: sheet_nm(SHEET_SYMBOL_MM)?,
                }))
            }
            Tool::Draw(DrawTool::Note) => {
                Some(Operation::Schematic(SchematicCommand::AddDrawing {
                    sheet,
                    item: SheetItem::Text {
                        at: sheet_nm(at)?,
                        text: self.drafts.note.clone(),
                        height_nm: Nm::from_mm_f64_rounded(self.drafts.note_height).ok()?,
                        rotation: Rotation::R0,
                    },
                }))
            }
            Tool::Draw(kind @ (DrawTool::Line | DrawTool::Rect)) => match self.draw_from.take() {
                None => {
                    self.draw_from = Some(at);
                    None
                }
                Some(from) if from == at => {
                    self.draw_from = Some(from);
                    None
                }
                Some(from) => Some(Operation::Schematic(SchematicCommand::AddDrawing {
                    sheet,
                    item: if kind == DrawTool::Line {
                        SheetItem::Line {
                            from: sheet_nm(from)?,
                            to: sheet_nm(at)?,
                        }
                    } else {
                        SheetItem::Rect {
                            min: sheet_nm([from[0].min(at[0]), from[1].min(at[1])])?,
                            max: sheet_nm([from[0].max(at[0]), from[1].max(at[1])])?,
                        }
                    },
                })),
            },
            _ => None,
        }
    }

    /// A sheet symbol dragged out as a rectangle from `a` to `b`.
    pub(super) fn sheet_symbol_rect(&self, a: Point, b: Point) -> Option<Operation> {
        let size = [(a[0] - b[0]).abs(), (a[1] - b[1]).abs()];
        if size[0] < 5.0 || size[1] < 5.0 {
            return None;
        }
        let name = self.drafts.sheet_name.trim();
        Some(Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
            sheet: Some(self.sheet),
            child: self.drafts.child,
            name: (!name.is_empty()).then(|| name.to_owned()),
            position: sheet_nm([a[0].min(b[0]), a[1].max(b[1])])?,
            size: sheet_nm(size)?,
        }))
    }

    /// Turn the selected label a quarter counter-clockwise from the way it
    /// is drawn (a port on a pin faces by itself until it is first turned).
    pub(super) fn rotated_item(&self, project: &Project) -> Option<Operation> {
        let Some(Item::Label(id)) = self.item else {
            return None;
        };
        let rotation = sparksmith_core::schematic::labels::current_rotation(project, id).ok()?;
        Some(Operation::Schematic(SchematicCommand::EditLabel {
            label: id,
            name: None,
            kind: None,
            rotation: Some(rotation.turned(1)),
        }))
    }

    /// The page and every symbol on the active sheet, for Fit.
    pub(super) fn sheet_extent(&self, project: &Project) -> Option<Bounds> {
        let m = TextMetric::default();
        let symbols = project
            .occurrences
            .iter()
            .filter(|o| o.sheet == self.sheet)
            .filter_map(|o| self.placed.get(&o.id)?.bounds(m));
        let items = self
            .scene
            .iter()
            .flat_map(|s| s.items.iter().filter_map(|(_, d)| d.bounds(m)));
        self.scene
            .as_ref()
            .and_then(|s| s.page)
            .into_iter()
            .chain(symbols)
            .chain(items)
            .reduce(Bounds::union)
    }

    /// Jump across sheets to the next (`step` 1) or previous (−1) place of
    /// the selected label's net or name: switch sheet, select it there and
    /// frame it.
    pub(super) fn jump(&mut self, engine: &Engine, step: isize) {
        let project = engine.project();
        let places = self.label_places(engine);
        if places.len() < 2 {
            return;
        }
        let here = self.item;
        let index = places
            .iter()
            .position(|(i, _, _, p)| Some(*i) == here && p.as_ref() == self.path.as_ref());
        let len = places.len() as isize;
        let next = index.map_or(0, |i| (i as isize + step).rem_euclid(len)) as usize;
        let Some((item, sheet, at, path)) = places.get(next).cloned() else {
            return;
        };
        self.switch_sheet(Some(sheet), project);
        self.set_path(path);
        self.select_item(Some(item), project);
        self.frame_request = Some(Bounds::point(at).inflated(15.0));
    }

    /// Every label and sheet pin of the selected label's net across sheets
    /// in page order (`schematic.net_places`); for a label on no net, the
    /// labels that share its name and scope.
    pub(super) fn label_places(&self, engine: &Engine) -> Vec<LabelPlace> {
        let project = engine.project();
        let Some(Item::Label(id)) = self.item else {
            return Vec::new();
        };
        let net = self.point_nets.get(&WireEnd::label(id)).copied();
        if let Some(net) = net
            && let Ok(sparksmith_core::QueryResult::NetPlaces(places)) =
                engine.query(sparksmith_core::Query::NetPlaces { net })
        {
            return places
                .places
                .iter()
                .filter_map(|p| match p.kind {
                    schematic::NetPlaceKind::Label { label, .. } => Some((
                        Item::Label(label),
                        p.sheet,
                        p.position,
                        p.path.clone().filter(|p| !p.symbols.is_empty()),
                    )),
                    schematic::NetPlaceKind::SheetPin { pin, .. } => Some((
                        Item::SheetPin(pin),
                        p.sheet,
                        p.position,
                        p.path.clone().filter(|p| !p.symbols.is_empty()),
                    )),
                    schematic::NetPlaceKind::Terminal { .. } => None,
                })
                .collect();
        }
        let Some(label) = project.label(id) else {
            return Vec::new();
        };
        let mut places: Vec<LabelPlace> = project
            .labels
            .iter()
            .filter(|l| {
                l.name.eq_ignore_ascii_case(&label.name)
                    && (l.kind.is_global() == label.kind.is_global())
                    && (label.kind.is_global() || l.sheet == label.sheet)
            })
            .map(|l| {
                (
                    Item::Label(l.id),
                    l.sheet,
                    schematic::labels::anchor(project, l),
                    self.path.clone().filter(|p| {
                        project
                            .sheet_use(p)
                            .is_some_and(|u| u.definition == l.sheet)
                    }),
                )
            })
            .collect();
        places.sort_by_key(|(_, s, _, _)| project.sheets.number(*s).unwrap_or(usize::MAX));
        places
    }
}
