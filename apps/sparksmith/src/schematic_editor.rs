//! Schematic content for the shared shell: one active sheet at a time
//! (labels, power ports, sheet symbols and furniture in [`sheet_ui`]). Control metrics and input ownership
//! follow Solidcraft ui_kit/{layout,fields}.rs and tools.rs; public kit controls,
//! fonts and palette are used directly. Electrical connectivity lives in core.
//!
//! The Properties card follows docs/sidebar-ia.md: one subject (the sheet,
//! an instance, a wire's net or the Place preview), fields that commit live
//! one typed command at a time, a reserved issue slot and a pinned footer.
//! Findings live in Issues; a refused field edit shows under its field.
use crate::about::{Subject as About, Target};
use crate::kit;
use crate::kit::card::{CardResponse, Inspector, IssueSlot, Region};
use crate::kit::hover_card::Over;
use crate::kit::severity::Level;
use crate::kit::toast::ToastAction;
use crate::place_palette::{ChooseAction, PaletteAction, PlacePalette};
use crate::refusal::{self, Origin};
use crate::resolve_parts::{self, ResolveAction, ResolveParts};
use crate::symbol_view;
use egui::{Pos2, Rect, Sense, Stroke, Vec2, pos2};
use sparksmith_core::completeness::{InstanceReport, PurchasingState};
use sparksmith_core::geometry::{Bounds, Transform2};
use sparksmith_core::instances::{self, NewInstance};
use sparksmith_core::issues::{IssueArea, IssueCounts, IssueScope, Severity};
use sparksmith_core::library::graphics::SHEET_GRID_MM;
use sparksmith_core::library::{Rotation, TextMetric, Unit};
use sparksmith_core::schematic::PlacedUnit;
use sparksmith_core::units::PointNm;
use sparksmith_core::{
    ComponentRef, DefinitionId, Endpoint, Engine, Id, InstanceCommand, Net, ObjectRef, Operation,
    Point, Project, Query, QueryResult, WireEnd,
    schematic::{self, ClipObject, SchematicCommand, WirePoint, WireTarget},
    updates::{ApplyUpdate, Change, InstanceChange},
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod blocks;
mod clipboard;
mod group;
pub(crate) use group::paint_box;
mod instance_card;
mod items_card;
mod marking_row;
mod menu;
mod net_card;
mod no_connect;
mod path_edit;
mod pin_badges;
mod sheet_card;
mod sheet_ui;
mod wire_tool;
pub(crate) use marking_row::forget as forget_marking_text;
pub use menu::Request as MenuRequest;
use sheet_ui::{DrawTool, Item, LabelTool};
pub use wire_tool::WIRE_KEYS;
use wire_tool::WireDraft;

/// An edit buffer for one field shown on the symbol: its lineage, label,
/// the effective text when loaded and the text being typed.
#[derive(Clone)]
struct FieldBuffer {
    field: DefinitionId,
    revision: sparksmith_core::FieldRef,
    label: String,
    loaded: String,
    text: String,
}

/// The refusal origin of a template row sent from the Place palette.
const PLACE_TEMPLATE: &str = "place-template";

/// A sheet action on the selected occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrange {
    Rotate,
    Mirror,
}

/// The opacity of a symbol the active assembly variant leaves off.
const NOT_FITTED_OPACITY: f32 = 0.45;
/// The canvas zoom range, in points per sheet millimetre. The low end frames
/// the largest page, A0, in a 600-point canvas.
const SCALE_MIN: f32 = 0.5;
const SCALE_MAX: f32 = 60.0;
/// Pick tolerance around drawn symbol content, in pixels.
const HIT_PX: f32 = 6.0;
/// Pick radius of a pin end or junction, and of a wire's path, in pixels.
const PIN_HIT_PX: f32 = 9.0;
const WIRE_HIT_PX: f32 = 6.0;
/// How near, in pixels, a Wire tool pointer snaps to a connection point
/// (pin end, junction, label, sheet pin): screen space, so it works the
/// same at every zoom and for pins off the grid.
const SNAP_PX: f32 = 12.0;
/// The radius of the Wire tool's snap marker ring, in pixels.
const SNAP_MARKER_PX: f32 = 7.0;
/// The junction dot's radius in sheet millimetres, and its on-screen bounds
/// in pixels so it stays visible zoomed out and tidy zoomed in.
const DOT_RADIUS_MM: f32 = 0.3;
const DOT_RADIUS_PX: (f32, f32) = (2.0, 10.0);

/// How a pin end is marked on the sheet, by the schematic convention: a
/// wired end needs no mark (a junction dot is drawn where three or more
/// conductors meet); an end still needing a decision shows the Issues
/// to-do ring; a decided no-connect shows a cross.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinMark {
    Wired,
    ToDo,
    NoConnect,
}

/// The pin mark of every terminal, from core's accounting (the same rule
/// that raises the Issues to-do for an unconnected terminal).
fn pin_marks(project: &Project) -> BTreeMap<Endpoint, PinMark> {
    let local_wires: BTreeSet<Endpoint> = project
        .wires
        .iter()
        .flat_map(|w| [w.from, w.to])
        .filter_map(WireEnd::terminal)
        .collect();
    let mut wired = local_wires.clone();
    for u in &project.sheets.uses {
        for e in &local_wires {
            if let Some(physical) = u.parts.get(&e.instance) {
                wired.insert(Endpoint {
                    instance: *physical,
                    ..*e
                });
            }
        }
    }
    sparksmith_core::nets::terminals(project)
        .into_iter()
        .map(|e| {
            let marked = project
                .instance(e.instance)
                .is_some_and(|i| i.no_connect.contains(&e.terminal));
            // A wired no-connect pin keeps its cross, as the print does:
            // Issues reports the conflict.
            let mark = if marked {
                PinMark::NoConnect
            } else if wired.contains(&e) {
                PinMark::Wired
            } else if sparksmith_core::nets::accounted_for(project, e) {
                PinMark::NoConnect
            } else {
                PinMark::ToDo
            };
            (e, mark)
        })
        .collect()
}

/// The junction dot radius on screen at `scale` pixels per millimetre.
/// The Junction tool's toast for a click on no wire.
const JUNCTION_MISS: &str =
    "No wire there: click on a wire or a crossing to place a junction point";

fn dot_radius(scale: f32) -> f32 {
    (DOT_RADIUS_MM * scale).clamp(DOT_RADIUS_PX.0, DOT_RADIUS_PX.1)
}
/// Half the nominal symbol box a library placement keeps clear, in mm: a
/// 25 × 15 mm box and half a sheet grid of clearance on each side.
const PLACE_HALF: [f64; 2] = [15.0, 10.0];
/// The search pitch of a library placement, in mm (sheet-grid multiples).
const PLACE_PITCH: [f64; 2] = [15.0, 10.0];

/// What the Properties card shows: exactly one subject at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Subject {
    /// A docked update review.
    Review,
    /// The Place tool: the COMPONENT preview.
    Place,
    Instance(Id),
    /// A picked wire and its net.
    Wire(Id),
    /// Several objects selected together.
    Group,
    /// The Wire tool with nothing picked.
    Wiring,
    /// A picked label, sheet symbol, sheet pin or drawing.
    Item(Item),
    /// A label or power-port tool.
    LabelTool(LabelTool),
    /// The sheet-symbol tool.
    SheetTool,
    /// The No connect tool.
    NoConnectTool,
    /// The Bus tool.
    BusTool,
    /// The 45-degree Bus entry tool.
    BusEntryTool,
    /// A note, line or rectangle tool.
    DrawTool(DrawTool),
    /// A selected schematic block.
    Block(Id),
    /// The Block dashed-area drawing tool.
    BlockTool,
    /// Nothing selected: the sheet.
    Sheet,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tool {
    #[default]
    Select,
    Place,
    Wire,
    /// Draw a schematic bus spine carrying a vector or named harness.
    Bus,
    /// Place a 45-degree bus entry tapping a member signal from a bus spine.
    BusEntry,
    /// Put junction points on wires and crossings, or remove them.
    Junction,
    /// Mark pins intentionally unused (no-connect), or clear the mark.
    NoConnect,
    Label(LabelTool),
    SheetSymbol,
    /// Draw a dashed rectangle or polygon boundary for a schematic block.
    BlockArea,
    Draw(DrawTool),
}

pub struct SchematicEditor {
    /// Two-finger scrolling across frames.
    trackpad: crate::navigation::Trackpad,
    tool: Tool,
    /// The label kind armed last: Label ▾'s upper part arms it again.
    label_kind: LabelTool,
    /// The sheet the canvas shows.
    sheet: sparksmith_core::SheetId,
    path: Option<sparksmith_core::model::sheet::SheetPath>,
    /// What the active sheet draws besides symbols and wires.
    scene: Option<sheet_ui::SceneCache>,
    /// The selected label, sheet symbol, sheet pin or drawing.
    item: Option<Item>,
    /// A dragged item and the pointer's offset from its anchor.
    item_drag: Option<(Item, Point)>,
    /// A dragged item and where its anchor would land.
    item_preview: Option<(Item, Point)>,
    /// A line or rectangle tool's first corner.
    draw_from: Option<Point>,
    /// A sheet symbol being dragged out: its first corner.
    rect_from: Option<Point>,
    /// What the label, sheet and drawing tools put down next.
    drafts: sheet_ui::Drafts,
    /// Edit buffers of the item and sheet cards: (key, loaded, text).
    item_text: Vec<(String, String, String)>,
    /// A number pair being edited in a card (key, values), committed when
    /// focus leaves the row.
    pair_buf: Option<(String, [f64; 2])>,
    /// A message for a toast on the next canvas frame.
    notice: Option<String>,
    /// Annotate options of the sheet card.
    annotate: (
        sparksmith_core::schematic::AnnotateOrder,
        sparksmith_core::schematic::AnnotateMode,
        sparksmith_core::schematic::Numbering,
    ),
    /// An annotation sent at this revision and the toast that says what it
    /// changed, once it applied.
    annotate_watch: Option<(u64, String, Option<u64>)>,
    /// An annotation that renames numbered designators, shown on the sheet
    /// card before it is sent: the revision it was previewed at and its
    /// changes.
    annotate_review: Option<(u64, Vec<sparksmith_core::schematic::annotate::Renumbered>)>,
    /// Every row of that review instead of the first eight.
    annotate_all: bool,
    /// The sheet of every wire and junction dot, once per revision.
    wire_sheets: BTreeMap<Id, sparksmith_core::SheetId>,
    dot_sheets: BTreeMap<WireEnd, sparksmith_core::SheetId>,
    component: Option<ComponentRef>,
    /// The selected instance and the occurrence that was picked.
    selected: Option<Id>,
    selected_occurrence: Option<Id>,
    selected_wire: Option<Id>,
    /// The selected path's picked corner, for Delete.
    selected_corner: Option<(Id, usize)>,
    /// The path's corner, free end or segment being dragged.
    path_drag: Option<path_edit::PathDrag>,
    /// The wire and segment under the pointer, as of the last frame.
    hovered_segment: Option<(Id, usize)>,
    /// What the thing under the pointer is (`about`).
    hover_card: crate::about::Card,
    /// Optional schematic overlay: show voltage-domain, drive, and strapping
    /// micro-pills beside pins (default OFF so default schematics stay clean).
    show_pin_badges: bool,
    /// Two or more objects selected together; one object is the single
    /// selection above.
    group: group::Group,
    /// The group being dragged.
    group_drag: Option<group::GroupDrag>,
    /// A selection rectangle being dragged out: where it started.
    box_from: Option<Pos2>,
    /// What Copy or Cut put aside for Paste.
    clipboard: Option<clipboard::Clipboard>,
    /// The pointer over the canvas in sheet millimetres, snapped: where
    /// ⌘V pastes.
    pointer: Option<Point>,
    /// Net-name edit buffer for the selected wire's net.
    net_label: Option<(Id, String)>,
    /// The wire the Wire tool is drawing.
    wire: Option<WireDraft>,
    /// The Wire tool's elbow runs vertical first (F).
    wire_flipped: bool,
    /// The Wire tool rounds new corners (A), by `wire_radius` mm.
    wire_arc: bool,
    wire_radius: f64,
    /// The picked corner's Radius field while it is edited.
    corner_radius: Option<((Id, usize), f64)>,
    draft_reference: String,
    draft_companion: String,
    draft_fields: Vec<FieldBuffer>,
    draft_position: Point,
    draft_rotation: Rotation,
    draft_mirror: bool,
    draft_id: Option<Id>,
    pan: Vec2,
    scale: f32,
    /// Each sheet's pan and zoom when another sheet was shown: coming
    /// back shows it as it was left (run 4, A10).
    sheet_views: BTreeMap<sparksmith_core::SheetId, (Vec2, f32)>,
    /// Dragged occurrence and the pointer's offset from its position.
    drag: Option<(Id, Point)>,
    /// Occurrence being dragged and its previewed position.
    preview: Option<(Id, Point)>,
    report: Option<(u64, Id, InstanceReport)>,
    fit_requested: bool,
    observed_revision: Option<u64>,
    nets_revision: Option<u64>,
    nets: Vec<Net>,
    /// Each wire's net, by wire ID, once per revision.
    wire_nets: BTreeMap<Id, Id>,
    /// The net of each junction, label and sheet pin, once per revision.
    point_nets: BTreeMap<WireEnd, Id>,
    /// Junction dots core derives from connectivity, once per revision.
    dots: Vec<(WireEnd, Point)>,
    /// How each pin end is marked, once per revision.
    pin_marks: BTreeMap<Endpoint, PinMark>,
    /// A refusal handed back to one card field: the field's id and the
    /// words shown under it until the field is edited again.
    refused: Option<(egui::Id, String)>,
    /// A property commit on this instance while its purchasing was in this
    /// state: the next frame says so when the commit left it unresolved.
    purchasing_watch: Option<(Id, PurchasingState)>,
    /// A wire that joined nets was applied directly at this revision: the
    /// status line to say once the engine took it, and the frame it was
    /// sent on.
    join_watch: Option<(u64, String, Option<u64>)>,
    /// The subject's issue slot at one document (revision and project).
    slot: Option<(crate::issue_reports::ViewKey, Subject, Option<IssueSlot>)>,
    /// The window's one report of every area, which the issue slot
    /// projects from ([`crate::issue_reports`]).
    reports: crate::issue_reports::SharedReports,
    /// Sheet bounds a locate asked the canvas to bring into view.
    frame_request: Option<Bounds>,
    /// The net card lists every member instead of the first eight.
    all_members: bool,
    /// What each occurrence draws, resolved by core once per revision so
    /// selection and hover never re-resolve.
    /// Shared so a frame can hold it while selection mutates the editor.
    placed: Arc<BTreeMap<Id, PlacedUnit>>,
    /// The extent of each resolved occurrence, with a wide text metric, so
    /// painting skips occurrences outside the view without measuring them.
    placed_bounds: BTreeMap<Id, Bounds>,
    /// The canvas size of the last frame, in points: the part the docked
    /// cards leave clear.
    view: Vec2,
    /// That clear part on screen, which the view centres on.
    clear: Rect,
    /// The Place tool's ghost: the component's first unit as core draws it
    /// in its own frame, resolved once per component and revision.
    ghost: Option<(ComponentRef, u64, PlacedUnit)>,
    update: crate::update_preview::UpdatePreview,
    /// The wire a review was opened for, at this revision: cancelling the
    /// review goes back to drawing it.
    wire_review: Option<(WireDraft, u64)>,
    /// Finds the component the Place tool puts down.
    palette: PlacePalette,
    /// A template row sent for create-and-place: the revision it was sent
    /// at and the component lineages then published.
    template_sent: Option<(u64, Vec<DefinitionId>)>,
    /// A palette row that takes the generator form first, and the search it came from.
    template_form: Option<(Box<crate::generators::MakeRequest>, String)>,
    /// A part being made off the UI thread for placement (slice D1).
    making: Option<crate::generators::Making>,
    /// Placement armed on a just-created component, at the revision that
    /// created it: Esc before anything else changed creates nothing.
    template_armed: Option<u64>,
    /// The values each instance placed now takes: what a generic part's
    /// search text named.
    place_values: Vec<sparksmith_core::catalog::generic::GenericValue>,
    /// Esc cancelled that placement: the app undoes the create at this
    /// revision.
    template_undo: Option<u64>,
    /// The first placement of a just-created component was sent at this
    /// revision: the app joins it to the create, one undo step.
    template_join: Option<u64>,
    /// A component the palette, opened from the PCB workspace, chose for
    /// the board, its explicit package/footprint choice (if any), and whether
    /// the palette has just made it.
    board_pick: Option<(
        ComponentRef,
        Option<sparksmith_core::model::PhysicalChoice>,
        bool,
    )>,
    /// An electrical choice in PCB → Place requested transitioning to the
    /// Schematic workspace while preserving `place_values` and `physical` (`DD1`).
    handoff_to_schematic: bool,
    /// Explicit package/footprint choice armed alongside `self.component`.
    physical: Option<sparksmith_core::model::PhysicalChoice>,
    /// The Resolve parts card.
    resolve: ResolveParts,
    /// New Part… was chosen: the app opens the component's Parts editor.
    new_part: Option<NewPartRequest>,
    /// Library sources' update marks, set by the app each frame.
    updates: Arc<Vec<sparksmith_core::catalog::UpdateAvailable>>,
    /// An instance's Update… for a revision only a library source holds:
    /// the app copies it in, then opens the review for that instance.
    library_update: Option<(Id, crate::library_sources::FolderPick)>,
    /// The right-click menu and what it is about.
    menu: crate::context_menu::State<menu::Target>,
    /// A menu row the app runs (a registry command, Edit component).
    menu_request: Option<menu::Request>,
    /// A card field the menu's Edit gives the keyboard to, by its key.
    focus_field: Option<String>,
    /// Schematic block selection, dashed-area tool, drag, and inspector state.
    blocks: blocks::State,
}

impl Default for SchematicEditor {
    fn default() -> Self {
        Self {
            trackpad: Default::default(),
            tool: Tool::Select,
            label_kind: LabelTool::Local,
            sheet: sparksmith_core::SheetId::FIRST,
            path: None,
            scene: None,
            item: None,
            item_drag: None,
            item_preview: None,
            draw_from: None,
            rect_from: None,
            drafts: Default::default(),
            item_text: Vec::new(),
            pair_buf: None,
            notice: None,
            annotate: Default::default(),
            annotate_watch: None,
            annotate_review: None,
            annotate_all: false,
            wire_sheets: BTreeMap::new(),
            dot_sheets: BTreeMap::new(),
            component: None,
            selected: None,
            selected_occurrence: None,
            selected_wire: None,
            selected_corner: None,
            path_drag: None,
            hovered_segment: None,
            hover_card: crate::about::Card::default(),
            show_pin_badges: false,
            group: Default::default(),
            group_drag: None,
            box_from: None,
            clipboard: None,
            pointer: None,
            net_label: None,
            wire: None,
            wire_flipped: false,
            wire_arc: false,
            wire_radius: wire_tool::DEFAULT_RADIUS_MM,
            corner_radius: None,
            draft_reference: String::new(),
            draft_companion: String::new(),
            draft_fields: Vec::new(),
            draft_position: [0.0; 2],
            draft_rotation: Rotation::R0,
            draft_mirror: false,
            draft_id: None,
            pan: Vec2::ZERO,
            scale: 12.0,
            sheet_views: BTreeMap::new(),
            drag: None,
            preview: None,
            report: None,
            fit_requested: false,
            observed_revision: None,
            nets_revision: None,
            nets: Vec::new(),
            wire_nets: BTreeMap::new(),
            point_nets: BTreeMap::new(),
            dots: Vec::new(),
            pin_marks: BTreeMap::new(),
            refused: None,
            purchasing_watch: None,
            join_watch: None,
            slot: None,
            reports: Default::default(),
            frame_request: None,
            all_members: false,
            placed: Arc::default(),
            placed_bounds: BTreeMap::new(),
            view: Vec2::ZERO,
            clear: Rect::NOTHING,
            ghost: None,
            update: Default::default(),
            wire_review: None,
            palette: PlacePalette::default(),
            template_sent: None,
            template_form: None,
            making: None,
            board_pick: None,
            handoff_to_schematic: false,
            physical: None,
            template_armed: None,
            place_values: Vec::new(),
            template_undo: None,
            template_join: None,
            resolve: ResolveParts::default(),
            updates: Arc::default(),
            library_update: None,
            new_part: None,
            menu: Default::default(),
            menu_request: None,
            focus_field: None,
            blocks: blocks::State::default(),
        }
    }
}

fn operation(command: SchematicCommand) -> Option<Operation> {
    Some(Operation::Schematic(command))
}

/// The drawn unit of an occurrence.
fn unit_of<'a>(
    project: &'a Project,
    occurrence: &sparksmith_core::SymbolOccurrence,
) -> Option<&'a Unit> {
    let instance = project.instance(occurrence.instance)?;
    instances::resolve(&project.library, instance)
        .ok()?
        .symbol
        .definition
        .units
        .iter()
        .find(|u| u.id == occurrence.unit)
}

/// The unit placing `component` puts down, drawn by core in its own frame.
/// Pin numbers are hidden: the ghost is an outline only.
fn ghost_unit(project: &Project, component: ComponentRef) -> Option<PlacedUnit> {
    let library = &project.library;
    let published = library.component(component)?;
    let symbol = library.symbol(*published.definition.representations.first()?)?;
    let unit = symbol.definition.units.first()?;
    schematic::definition_unit(
        library,
        schematic::DefinitionUnit {
            symbol: &symbol.definition,
            unit: unit.id,
            component: &published.definition,
            component_name: &published.meta.name,
            physical: None,
        },
    )
    .ok()
}

/// What placing `component` creates: its first representation and unit and
/// either the explicitly chosen `physical` implementation/footprint or (when
/// unambiguous / omitted) its first offered implementation.
fn choices_for(
    project: &Project,
    component: ComponentRef,
    physical: Option<sparksmith_core::model::PhysicalChoice>,
) -> Option<(NewInstance, &Unit)> {
    let first = sparksmith_core::instances::first_choices(project, component)?;
    let library = &project.library;
    let published = library.component(component)?;
    let symbol_ref = *published
        .definition
        .representations
        .iter()
        .find(|r| r.id == first.representation)?;
    let unit = library.symbol(symbol_ref)?.definition.unit(first.unit)?;
    let chosen_physical = match physical {
        Some(choice) => {
            let b_ref = published.definition.implementation(choice.binding)?;
            let binding = library.binding(b_ref)?;
            if !binding
                .definition
                .footprints
                .iter()
                .any(|f| f.id == choice.footprint)
            {
                return None;
            }
            Some(choice)
        }
        None => first.physical,
    };
    Some((
        NewInstance {
            sheet: None,
            component,
            designator: None,
            properties: Vec::new(),
            representation: Some(first.representation),
            unit: Some(first.unit),
            position: Some(PointNm::ORIGIN),
            physical: chosen_physical,
        },
        unit,
    ))
}

/// What placing `component` creates when no explicit package choice is given.
fn first_choices(project: &Project, component: ComponentRef) -> Option<(NewInstance, &Unit)> {
    choices_for(project, component, None)
}

/// A component lineage and the values a new Part of it is rated at.
pub type NewPartRequest = (
    sparksmith_core::DefinitionId,
    Vec<(
        sparksmith_core::FieldRef,
        sparksmith_core::fields::FieldValue,
    )>,
);

impl SchematicEditor {
    /// The whole subject slot for the right column: the docked update
    /// review, the Choose part dialog, or the Properties card with its
    /// issue slot and pinned footer (docs/sidebar-ia.md, "Layout").
    pub fn subject_slot(&mut self, ui: &mut egui::Ui, engine: &Engine) -> CardResponse<Operation> {
        self.refresh_connectivity(engine);
        if self.update.is_open() {
            return CardResponse::output(self.update.show(ui, engine));
        }
        if self.dialog_open() {
            return CardResponse::output(self.dialog(ui, engine));
        }
        let inspector = self.inspector_card(engine);
        kit::card::card(ui, &inspector, |ui, region| {
            self.card_region(ui, engine, region)
        })
    }

    /// Whether a docked dialog takes the subject slot: Choose part.
    fn dialog_open(&self) -> bool {
        self.palette.choosing() && !self.update.is_open()
    }

    /// The docked dialog in the subject slot `ui` offers (Choose part);
    /// returns the operation it issues.
    fn dialog(&mut self, ui: &mut egui::Ui, engine: &Engine) -> Option<Operation> {
        match self.palette.choose_dialog(ui, engine)? {
            ChooseAction::Assign { instances, part } => {
                Some(resolve_parts::assign(instances, Some(part)))
            }
            ChooseAction::UpdateAndAssign {
                instances,
                part,
                target,
            } => self.stage_update(
                engine,
                resolve_parts::update_and_assign(instances, part, target),
            ),
            ChooseAction::NewPart(request) => {
                self.resolve.close();
                self.new_part = Some(request);
                None
            }
            ChooseAction::Cancel => None,
        }
    }

    /// The Resolve parts window, while open. Choose… opens the docked
    /// dialog and the window steps aside until the dialog closes, then
    /// shows the updated table; Select on sheet keeps it open.
    fn resolve_window(&mut self, ctx: &egui::Context, engine: &Engine) {
        if self.palette.choosing() {
            return;
        }
        match self.resolve.window(ctx, engine) {
            Some(ResolveAction::Choose { query, instances }) => {
                self.palette.open_assign(query, instances);
            }
            Some(ResolveAction::Select(id)) => {
                self.select(Some(id), None, engine.project());
            }
            Some(ResolveAction::NewPart { component, values }) => {
                self.resolve.close();
                self.new_part = Some((component.id, values));
            }
            Some(ResolveAction::Close) | None => {}
        }
    }

    /// New Part… from Resolve parts or Choose…, once.
    pub fn take_new_part(&mut self) -> Option<NewPartRequest> {
        self.new_part.take()
    }

    /// The Place palette, for the app's library sources (S3): its context,
    /// its events and the other-revision choice.
    /// A row the palette chose that takes the generator form, once.
    pub fn take_template_form(&mut self) -> Option<(Box<crate::generators::MakeRequest>, String)> {
        self.template_form.take()
    }

    /// The create to undo because its placement was cancelled, once, with
    /// the revision it is valid at.
    pub fn take_template_undo(&mut self) -> Option<u64> {
        self.template_undo.take()
    }

    /// The revision the first placement of a just-created component was
    /// sent at, once: the app joins that placement to the create
    /// ([`Engine::join_last_step`]), so one undo takes back both.
    pub fn take_template_join(&mut self) -> Option<u64> {
        self.template_join.take()
    }

    /// A component just created from a template: arm placement of it.
    pub fn arm_created(&mut self, ctx: &egui::Context, engine: &Engine, component: ComponentRef) {
        if self.palette.for_board() {
            self.board_pick = Some((component, None, true));
            return;
        }
        let project = engine.project();
        let name = project
            .library
            .component(component)
            .map_or_else(|| "the component".to_owned(), |c| c.meta.name.clone());
        if first_choices(project, component).is_none() {
            let text = format!("Created {name}; it has no symbol to place");
            kit::toast::post(ctx, Level::Warning, text, vec![ToastAction::Undo]);
            return;
        }
        self.select(None, None, project);
        self.component = Some(component);
        self.physical = None;
        self.tool = Tool::Place;
        self.wire = None;
        self.template_armed = Some(engine.revision());
        let text = format!("Created {name}: click the sheet to place it, Esc to cancel");
        kit::toast::post(ctx, Level::Ok, text, Vec::new());
    }

    /// A generator preset or generic part chosen in the palette: place the
    /// part the project holds, open the generator form on one an older
    /// version made (it says what making it again does), or make it off
    /// the UI thread and arm its placement once it is applied.
    fn choose_made(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        standing: &sparksmith_core::library::generated::Standing,
        request: crate::generators::MakeRequest,
        query: String,
    ) {
        use sparksmith_core::library::generated::Standing;
        self.place_values.clone_from(&request.values);
        match standing {
            Standing::Held { .. } | Standing::Newer { .. } => {
                if let Some(component) =
                    sparksmith_core::catalog::generic::generators::component_of(standing)
                {
                    if self.palette.for_board() {
                        self.board_pick = Some((component, None, false));
                    } else {
                        self.component = Some(component);
                        self.physical = None;
                        self.tool = Tool::Place;
                    }
                }
            }
            Standing::Update { .. } if self.palette.for_board() => {
                let text = "An older generator version made this part: make it again from the \
                            schematic's Place";
                kit::toast::post(ctx, Level::Warning, text, Vec::new());
            }
            Standing::Update { .. } => {
                self.tool = Tool::Select;
                self.template_form = Some((Box::new(request), query));
            }
            Standing::New | Standing::Invalid { .. } => {
                self.tool = Tool::Select;
                self.making = crate::generators::make(
                    ctx,
                    engine,
                    request,
                    crate::generators::Into::Part(
                        sparksmith_core::library::generated::GeneratorScope::Component,
                    ),
                );
            }
        }
    }

    /// The part being made to place.
    pub fn making(&self) -> Option<&crate::generators::Making> {
        self.making.as_ref()
    }

    /// The answer to a part chosen for make-and-place: the command once the
    /// part is made; a refusal reopens the palette with it, success arms
    /// placement.
    fn settle_template(&mut self, ctx: &egui::Context, engine: &Engine) -> Option<Operation> {
        if let Some(done) = self.making.as_mut().and_then(|making| making.poll(engine)) {
            self.making = None;
            match done {
                Ok(operation) => {
                    refusal::mark(ctx, Origin::Dialog(egui::Id::unique(PLACE_TEMPLATE)));
                    self.template_sent = Some((
                        engine.revision(),
                        crate::generators::published_components(engine),
                    ));
                    return Some(operation);
                }
                Err(why) => {
                    self.tool = Tool::Place;
                    self.palette.refuse(why);
                    return None;
                }
            }
        }
        let (revision, before) = self.template_sent.as_ref()?;
        if let Some(why) = refusal::claim(ctx, Origin::Dialog(egui::Id::unique(PLACE_TEMPLATE))) {
            self.template_sent = None;
            self.tool = Tool::Place;
            self.palette.refuse(why);
        } else if !engine.still_at(*revision) {
            let created = crate::generators::new_component(engine, before);
            self.template_sent = None;
            if let Some(component) = created {
                self.arm_created(ctx, engine, component);
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn palette_ref(&self) -> &PlacePalette {
        &self.palette
    }

    pub fn palette_mut(&mut self) -> &mut PlacePalette {
        &mut self.palette
    }

    /// Place component from the PCB workspace (`pcb.place`): open the
    /// Place palette for the board. What it chooses comes back through
    /// [`Self::take_board_pick`].
    pub fn open_board_place(&mut self) {
        self.tool = Tool::Select;
        self.template_armed = None;
        self.place_values.clear();
        self.palette.open_for_board();
    }

    /// Whether the palette is choosing, or making, a part for the board.
    pub fn board_place_active(&self) -> bool {
        self.palette.for_board()
            && (self.palette.is_open() || self.making.is_some() || self.template_sent.is_some())
    }

    /// The Place palette over the PCB canvas `area` while it chooses a part
    /// for the board: board-only mechanical parts place directly on the board,
    /// while electrical parts transition cleanly into Schematic placement
    /// preserving `place_values` and `physical` (`DD1`).
    pub fn board_palette(
        &mut self,
        ui: &mut egui::Ui,
        area: egui::Rect,
        engine: &Engine,
    ) -> Option<Operation> {
        let made = self.settle_template(ui.ctx(), engine);
        let project = engine.project();
        let placeable = |c: ComponentRef| crate::pcb_editor::board_part(project, c, None).is_some();
        let mut handed_off = false;
        match self.palette.show(ui, area, engine, &placeable) {
            Some(PaletteAction::PlaceInSchematic(inner)) => {
                handed_off = true;
                self.palette.set_for_board(false);
                self.handoff_to_schematic = true;
                match *inner {
                    PaletteAction::Generic(candidate) => {
                        let request = crate::generators::MakeRequest::of_candidate(&candidate);
                        let query = self.palette.query().to_owned();
                        self.choose_made(ui.ctx(), engine, &candidate.standing, request, query);
                    }
                    PaletteAction::FromTemplate { hit, query } => {
                        let request = crate::generators::MakeRequest::of_preset(&hit);
                        self.choose_made(ui.ctx(), engine, &hit.standing, request, query);
                    }
                    PaletteAction::Place {
                        component,
                        physical,
                        ..
                    }
                    | PaletteAction::Pick {
                        component,
                        physical,
                    } => {
                        self.component = Some(component);
                        self.physical = physical;
                        self.tool = Tool::Place;
                    }
                    PaletteAction::Close
                    | PaletteAction::Assign { .. }
                    | PaletteAction::UpdateAndAssign { .. }
                    | PaletteAction::PlaceInSchematic(_) => {}
                }
            }
            Some(
                PaletteAction::Place {
                    component,
                    physical,
                    ..
                }
                | PaletteAction::Pick {
                    component,
                    physical,
                },
            ) => {
                self.palette.close();
                self.board_pick = Some((component, physical, false));
            }
            Some(PaletteAction::FromTemplate { hit, query }) => {
                let request = crate::generators::MakeRequest::of_preset(&hit);
                self.choose_made(ui.ctx(), engine, &hit.standing, request, query);
            }
            Some(PaletteAction::Generic(candidate)) => {
                let request = crate::generators::MakeRequest::of_candidate(&candidate);
                let query = self.palette.query().to_owned();
                self.choose_made(ui.ctx(), engine, &candidate.standing, request, query);
            }
            _ => {}
        }
        if !handed_off {
            // Only clear schematic placement state when staying in board mode.
            self.place_values.clear();
            self.tool = Tool::Select;
        }
        made
    }

    /// Whether PCB → Place handed an electrical part off to Schematic (once).
    pub fn take_handoff_to_schematic(&mut self) -> bool {
        std::mem::take(&mut self.handoff_to_schematic)
    }

    /// The component chosen for the board, once, its explicit physical choice
    /// (if any), and whether the palette has just made it.
    pub fn take_board_pick(
        &mut self,
    ) -> Option<(
        ComponentRef,
        Option<sparksmith_core::model::PhysicalChoice>,
        bool,
    )> {
        self.board_pick.take()
    }

    /// Where a library folder placement goes: the sheet-grid point nearest
    /// the view centre, inside the view, where a nominal symbol box with
    /// clearance clears every drawn symbol. The folder's symbol is not in
    /// the project before the transaction, so its own size is not known.
    /// With no free point in view it is the view centre.
    pub fn place_point(&self) -> sparksmith_core::geometry::Point {
        let scale = f64::from(self.scale).max(f64::EPSILON);
        let snap = |v: f64| (v / SHEET_GRID_MM).round() * SHEET_GRID_MM;
        let centre = [
            snap(f64::from(-self.pan.x) / scale),
            snap(f64::from(self.pan.y) / scale),
        ];
        // Half the view in mm, less the box, bounds the search.
        let reach = [
            (f64::from(self.view.x) / scale / 2.0 - PLACE_HALF[0]).max(0.0),
            (f64::from(self.view.y) / scale / 2.0 - PLACE_HALF[1]).max(0.0),
        ];
        let free = |at: [f64; 2]| {
            !self.placed_bounds.values().any(|b| {
                at[0] - PLACE_HALF[0] < b.max[0]
                    && at[0] + PLACE_HALF[0] > b.min[0]
                    && at[1] - PLACE_HALF[1] < b.max[1]
                    && at[1] + PLACE_HALF[1] > b.min[1]
            })
        };
        let mut candidates: Vec<[f64; 2]> = (-8i8..=8)
            .flat_map(|row| (-8i8..=8).map(move |column| (row, column)))
            .map(|(row, column)| {
                [
                    f64::from(column) * PLACE_PITCH[0],
                    f64::from(row) * PLACE_PITCH[1],
                ]
            })
            .filter(|d| d[0].abs() <= reach[0] && d[1].abs() <= reach[1])
            .collect();
        // Nearest first; ties right, then down, so equal inputs give one
        // answer.
        candidates.sort_by(|a, b| {
            let distance = |d: &[f64; 2]| d[0].hypot(d[1]);
            distance(a)
                .total_cmp(&distance(b))
                .then(b[1].total_cmp(&a[1]))
                .then(a[0].total_cmp(&b[0]))
        });
        candidates
            .into_iter()
            .map(|d| [snap(centre[0] + d[0]), snap(centre[1] + d[1])])
            .find(|at| free(*at))
            .unwrap_or(centre)
    }

    /// After a library placement: select the new instance and bring it into
    /// view when it is outside.
    pub fn reveal_placed(
        &mut self,
        instance: Id,
        position: sparksmith_core::geometry::Point,
        project: &Project,
    ) {
        self.select_instance(Some(instance), project);
        let scale = self.scale;
        let at = Vec2::new(position[0] as f32, -position[1] as f32) * scale;
        let half = self.view / 2.0 - Vec2::new(PLACE_HALF[0] as f32, PLACE_HALF[1] as f32) * scale;
        let screen = at + self.pan;
        if screen.x.abs() > half.x.max(0.0) || screen.y.abs() > half.y.max(0.0) {
            self.pan = -at;
        }
    }

    /// Pan the schematic canvas so `center_mm` sits in the middle of the viewport.
    pub fn focus_spot_mm(&mut self, center_mm: [f64; 2]) {
        self.pan = -Vec2::new(center_mm[0] as f32, -center_mm[1] as f32) * self.scale;
    }

    /// Open the update review for `change` (the palette's "Update project
    /// copy" after `library.import`), with a checkbox per instance and
    /// `note` (what the import already did) above the changes.
    pub fn review_update(&mut self, engine: &Engine, change: Change, note: Option<String>) {
        let _ = self.stage_update(engine, change.clone());
        self.update.begin_choosing(engine, change, note);
    }

    /// The docked update review, for the app's Esc.
    pub fn review_mut(&mut self) -> &mut crate::update_preview::UpdatePreview {
        &mut self.update
    }

    /// How the last update review closed, once.
    pub fn take_review_closed(&mut self) -> Option<crate::update_preview::Closed> {
        self.update.take_closed()
    }

    /// The library sources' update marks, for the instance Update… row.
    pub fn set_updates(&mut self, updates: Arc<Vec<sparksmith_core::catalog::UpdateAvailable>>) {
        self.updates = updates;
    }

    /// An instance's Update… for a revision a library source holds, once.
    pub fn take_library_update(&mut self) -> Option<(Id, crate::library_sources::FolderPick)> {
        self.library_update.take()
    }

    fn stage_update(&mut self, engine: &Engine, change: Change) -> Option<Operation> {
        self.update.begin(engine, change);
        self.tool = Tool::Select;
        self.wire = None;
        self.drag = None;
        self.preview = None;
        None
    }

    fn stage_update_with_note(
        &mut self,
        engine: &Engine,
        change: Change,
        note: String,
    ) -> Option<Operation> {
        self.update.begin_with_note(engine, change, note);
        self.tool = Tool::Select;
        self.wire = None;
        self.drag = None;
        self.preview = None;
        None
    }

    /// The net a wire end would join, from this revision's connectivity.
    fn target_net(&self, project: &Project, target: WireTarget) -> Option<Id> {
        match target {
            WireTarget::Terminal(mut e) => {
                if let Some(physical) = self
                    .path
                    .as_ref()
                    .and_then(|p| project.sheet_use(p))
                    .and_then(|u| u.parts.get(&e.instance))
                {
                    e.instance = *physical;
                }
                self.nets
                    .iter()
                    .find(|n| n.terminals.contains(&e))
                    .map(|n| n.id)
            }
            WireTarget::Junction(j) => project
                .wires_at(WireEnd::Junction(j))
                .find_map(|w| self.wire_nets.get(&w.id).copied()),
            WireTarget::Label(l) => self.point_nets.get(&WireEnd::Label(l)).copied(),
            WireTarget::SheetPin(p) => self.point_nets.get(&WireEnd::SheetPin(p)).copied(),
            WireTarget::OnWire(p) => self.wire_nets.get(&p.wire).copied(),
            WireTarget::Free(_) => None,
        }
    }

    /// A drawn wire's `plan`, which is not blocked; `over` names the pins
    /// its path runs over. An ordinary join applies at once, one undo step, and says
    /// what changed in a status toast. The review opens only when core says
    /// the join needs one (`UpdatePlan::needs_review`): it touches routed
    /// copper, or it merges two nets that each carry a name of their own,
    /// such as VBUS and GND.
    fn join(
        &mut self,
        engine: &Engine,
        plan: sparksmith_core::updates::UpdatePlan,
        over: &[String],
    ) -> Option<Operation> {
        let change = plan.change.clone();
        if !over.is_empty() {
            return self.stage_update_with_note(engine, change, extra_pins_note(over));
        }
        if plan.needs_review() {
            return self.stage_update(engine, change);
        }
        self.join_watch = Some((
            engine.revision(),
            joined_line(crate::update_preview::applied_line(&plan), over),
            None,
        ));
        Some(Operation::Update(Box::new(ApplyUpdate {
            expected_revision: plan.revision,
            change,
            remove_conflicting_tracks: false,
            merge_named_nets: false,
        })))
    }

    /// Open the review for a schematic `command` core refused because it
    /// merges named nets (`UpdatePlan::merges_named`) or changes the pads a
    /// routed net joins (`UpdatePlan::touches_routed`): a label or power
    /// port placed or renamed, a paste, a junction or a sheet pin. Whatever
    /// tool sent it, the person sees the nets, what joins them and the
    /// copper it removes, and Apply makes the change (Beta.2 QA
    /// BUG-S2-01). A conflict the reviewed change does not block (a placed
    /// pin joins a routed net, though no track meets its pad) opens the
    /// review too, so a refusal that says to review it never dead-ends.
    /// False when the refusal had another cause.
    pub(crate) fn review_refused(
        &mut self,
        engine: &Engine,
        command: &SchematicCommand,
        error: &sparksmith_core::Error,
    ) -> bool {
        let change = Change::Schematic {
            command: command.clone(),
        };
        let plan = engine.preview_update(change.clone());
        let reviewable =
            plan.needs_review() || matches!(error, sparksmith_core::Error::Conflict(_));
        if !reviewable || !plan.blockers.is_empty() {
            return false;
        }
        let _ = self.stage_update(engine, change);
        true
    }

    /// Select `label` and give its name field the keyboard, as the menu's
    /// Edit does.
    #[cfg(test)]
    pub(crate) fn edit_label(&mut self, project: &Project, label: Id) {
        self.select_item(Some(Item::Label(label)), project);
        self.focus_field = Some(format!("label/{label}/name"));
    }

    /// The part of the last frame's canvas the docked cards leave clear.
    #[cfg(test)]
    pub(crate) fn clear_rect(&self) -> Rect {
        self.clear
    }

    /// Where sheet millimetres land on the last frame's canvas, as the
    /// canvas maps them (UI tests click sheet points through it).
    #[cfg(test)]
    pub(crate) fn screen_point(&self, p: Point) -> Pos2 {
        symbol_view::View {
            origin: self.clear.center() + self.pan,
            scale: self.scale,
        }
        .screen(p)
    }

    /// Whether an impact review (removal, disconnect) is open.
    #[cfg(test)]
    pub(crate) fn reviewing(&self) -> bool {
        self.update.is_open()
    }

    /// Delete a label, sheet symbol, sheet pin or drawing. It applies at
    /// once, unless it would take terminals off a routed net: that opens the
    /// review, as removing a part or a wire does, and keeps the selection.
    fn remove_item(&mut self, engine: &Engine, item: Item) -> Option<Operation> {
        let operation = sheet_ui::removed(item);
        if let Operation::Schematic(command) = &operation {
            let change = Change::Schematic {
                command: command.clone(),
            };
            let plan = engine.preview_update(change.clone());
            if plan.touches_routed()
                || !plan.removed_placements.is_empty()
                || matches!(item, Item::SheetSymbol(_))
            {
                return self.stage_update(engine, change);
            }
        }
        self.item = None;
        Some(operation)
    }

    /// Say a directly applied join once the engine took it.
    fn say_join(&mut self, ctx: &egui::Context, engine: &Engine) {
        let Some((revision, text, seen)) = self.join_watch.take() else {
            return;
        };
        let frame = ctx.cumulative_frame_nr();
        let Some(seen) = seen else {
            self.join_watch = Some((revision, text, Some(frame)));
            return;
        };
        if frame == seen {
            self.join_watch = Some((revision, text, Some(seen)));
            return;
        }
        if !engine.still_at(revision) {
            kit::toast::post(
                ctx,
                kit::severity::Level::Ok,
                text,
                vec![kit::toast::ToastAction::Undo],
            );
        }
    }

    fn refresh_connectivity(&mut self, engine: &Engine) {
        if self.nets_revision != Some(engine.revision()) {
            let project = engine.project();
            if project.sheet(self.sheet).is_none() {
                self.sheet = project.sheets.first();
            }
            if self
                .path
                .as_ref()
                .and_then(|p| project.sheet_use(p))
                .is_none_or(|u| u.definition != self.sheet)
            {
                self.set_path(
                    project
                        .sheets
                        .uses
                        .iter()
                        .find(|u| u.definition == self.sheet)
                        .map(|u| u.path.clone()),
                );
            }
            self.nets = schematic::nets(engine.project()).to_vec();
            self.wire_nets =
                sparksmith_core::nets::wire_nets_in(engine.project(), self.path.as_ref());
            self.point_nets =
                sparksmith_core::nets::point_nets_in(engine.project(), self.path.as_ref());
            self.dots = schematic::junction_dots(engine.project());
            self.dot_sheets = self
                .dots
                .iter()
                .filter_map(|(end, _)| Some((*end, schematic::end_sheet(engine.project(), *end)?)))
                .collect();
            self.wire_sheets = engine
                .project()
                .wires
                .iter()
                .map(|w| (w.id, w.sheet))
                .collect();
            self.pin_marks = pin_marks(engine.project());
            self.prune_group(engine.project());
            self.prune_block_selection(engine.project());
            self.placed = Arc::new(
                engine
                    .project()
                    .occurrences
                    .iter()
                    .filter_map(|o| {
                        Some((
                            o.id,
                            schematic::placed_unit_in(engine.project(), o.id, self.path.as_ref())
                                .ok()?,
                        ))
                    })
                    .collect(),
            );
            // Generous: a full em per character, so no drawn text sticks
            // out of the box the culling uses.
            let wide = TextMetric { advance: 1.0 };
            self.placed_bounds = self
                .placed
                .iter()
                .filter_map(|(id, p)| Some((*id, p.bounds(wide)?)))
                .collect();
            self.nets_revision = Some(engine.revision());
        }
        self.refresh_scene(engine);
    }

    pub fn ribbon(&mut self, engine: &Engine) -> crate::shell::Ribbon {
        use crate::shell::{Group, Ribbon, Tab, Tool as Button};
        let reviewing = self.update.is_open();
        let arrangeable = !reviewing && self.can_arrange(engine.project());
        Ribbon {
            tabs: vec![Tab {
                id: "sheet",
                label: "Sheet",
                active: true,
            }],
            groups: vec![
                Group {
                    label: "Select",
                    tools: vec![
                        Button::new("select", "select", "Select")
                            .selected(self.tool == Tool::Select)
                            .tip("Select and move symbols and wires"),
                    ],
                },
                Group {
                    label: "Create",
                    tools: vec![
                        Button::new("place", "component", "Place")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Place)
                            .tip("Find a component and place it"),
                        Button::new("wire", "line", "Wire")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Wire)
                            .tip("Connect two terminals"),
                        Button::new("bus", "line", "Bus")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Bus)
                            .tip("Draw a vector bus (DATA[0..7]) or named harness"),
                        Button::new("bus-entry", "line", "Bus entry")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::BusEntry)
                            .tip("Tap a 45-degree member entry from a bus spine"),
                        Button::new("junction", "point", "Junction")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Junction)
                            .tip("Join wires at a point, or remove a junction point"),
                        Button::new("no-connect", "close", "No connect")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::NoConnect)
                            .tip("Mark a pin intentionally unused, or clear the mark"),
                        Button::family(
                            Button::new(
                                match self.label_kind {
                                    LabelTool::Global => "global-label",
                                    LabelTool::Hierarchical => "hierarchical-label",
                                    LabelTool::Local | LabelTool::Power => "label",
                                },
                                "point",
                                "Label",
                            )
                            .enabled(!reviewing)
                            .tip(match self.label_kind {
                                LabelTool::Global => "Place a global label",
                                LabelTool::Hierarchical => "Place a hierarchical label",
                                LabelTool::Local | LabelTool::Power => "Place a net label",
                            }),
                            vec![
                                Button::new("label", "point", "Net label")
                                    .enabled(!reviewing)
                                    .selected(self.tool == Tool::Label(LabelTool::Local))
                                    .tip("Join same-named labels on this sheet"),
                                Button::new("global-label", "point", "Global label")
                                    .enabled(!reviewing)
                                    .selected(self.tool == Tool::Label(LabelTool::Global))
                                    .tip("Join same-named labels on every sheet"),
                                Button::new("hierarchical-label", "point", "Hierarchical label")
                                    .enabled(!reviewing)
                                    .selected(self.tool == Tool::Label(LabelTool::Hierarchical))
                                    .tip("Join the sheet pin of this name on the parent sheet"),
                            ],
                        ),
                        Button::new("power", "point", "Power")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Label(LabelTool::Power))
                            .tip("Place a power or ground port: GND, +3V3, VBUS"),
                        Button::new("block", "rect", "Block")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::BlockArea)
                            .tip("Group selected symbols into a block, or draw a dashed block area"),
                    ],
                },
                Group {
                    label: "Sheets",
                    tools: vec![
                        Button::new("sheet-symbol", "folder", "Sheet")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::SheetSymbol)
                            .tip("Draw a sheet symbol for a new child sheet"),
                        Button::new("add-sheet", "new", "Add sheet")
                            .enabled(!reviewing)
                            .tip("Add a page to the schematic"),
                        Button::new("annotate", "list", "Annotate")
                            .enabled(!reviewing && !engine.project().instances.is_empty())
                            .tip("Number designators across sheets; existing ones stay"),
                    ],
                },
                Group {
                    label: "Draw",
                    tools: vec![
                        Button::new("note", "list", "Note")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Draw(DrawTool::Note))
                            .tip("Add a text note"),
                        Button::new("draw-line", "line", "Line")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Draw(DrawTool::Line))
                            .tip("Draw a line: click its two ends"),
                        Button::new("draw-rect", "rect", "Rectangle")
                            .enabled(!reviewing)
                            .selected(self.tool == Tool::Draw(DrawTool::Rect))
                            .tip("Draw a rectangle: click two corners"),
                    ],
                },
                Group {
                    label: "Arrange",
                    tools: vec![
                        Button::new("rotate", "spin", "Rotate")
                            .enabled(arrangeable || matches!(self.item, Some(Item::Label(_))))
                            .tip("Turn the selected symbol or label 90° counter-clockwise"),
                        Button::new("mirror", "mirror", "Mirror")
                            .enabled(arrangeable)
                            .tip("Mirror the selected symbol left to right"),
                    ],
                },
                Group {
                    label: "Inspect",
                    tools: vec![
                        Button::new("resolve", "component", "Resolve")
                            .enabled(!reviewing)
                            .selected(self.resolve.is_open())
                            .tip("Resolve parts: choose one manufacturer part per group of instances"),
                        Button::new("pin-badges", "list", "Pin badges")
                            .selected(self.show_pin_badges)
                            .tip("Show voltage domain, drive, and strapping badges beside schematic pins"),
                    ],
                },
            ],
            notice: None,
        }
    }

    pub fn on_tool(&mut self, tool: &str, engine: &Engine) -> Option<Operation> {
        let next = match tool {
            "select" => Tool::Select,
            "place" => Tool::Place,
            "wire" => Tool::Wire,
            "bus" => Tool::Bus,
            "bus-entry" => Tool::BusEntry,
            "junction" => Tool::Junction,
            "no-connect" => Tool::NoConnect,
            "label" => Tool::Label(LabelTool::Local),
            "global-label" => Tool::Label(LabelTool::Global),
            "hierarchical-label" => Tool::Label(LabelTool::Hierarchical),
            "power" => Tool::Label(LabelTool::Power),
            "block" => return self.activate_block_tool(engine),
            "sheet-symbol" => Tool::SheetSymbol,
            "note" => Tool::Draw(DrawTool::Note),
            "draw-line" => Tool::Draw(DrawTool::Line),
            "draw-rect" => Tool::Draw(DrawTool::Rect),
            "add-sheet" => {
                return Some(Operation::Schematic(SchematicCommand::AddSheet {
                    name: None,
                    paper: None,
                    orientation: None,
                }));
            }
            "annotate" => {
                self.select(None, None, engine.project());
                self.tool = Tool::Select;
                return self.annotation(engine);
            }
            "rotate" if self.item.is_some() => return self.rotated_item(engine.project()),
            "rotate" => return self.arranged_selection(engine, Arrange::Rotate),
            "mirror" => return self.arranged_selection(engine, Arrange::Mirror),
            "resolve" => {
                if self.resolve.is_open() {
                    self.resolve.close();
                } else {
                    self.select(None, None, engine.project());
                    self.palette.close();
                    self.tool = Tool::Select;
                    self.resolve.open();
                }
                return None;
            }
            "pin-badges" => {
                self.show_pin_badges = !self.show_pin_badges;
                return None;
            }
            _ => return None,
        };
        // A creation tool takes over the panel, so the selection is released.
        if next != Tool::Select {
            self.select(None, None, engine.project());
        }
        self.template_armed = None;
        if next == Tool::Place {
            // One tool owns the card: Place closes Resolve parts.
            self.resolve.close();
            self.palette.open();
        } else {
            self.palette.close();
        }
        if let Tool::Label(
            kind @ (LabelTool::Local | LabelTool::Global | LabelTool::Hierarchical),
        ) = next
        {
            self.label_kind = kind;
        }
        self.tool = next;
        self.wire = None;
        self.draw_from = None;
        self.rect_from = None;
        self.blocks.clear_draft();
        None
    }

    /// What the Properties card shows now.
    /// Whether a selection is there that the delete key removes.
    pub fn can_delete(&self, project: &Project) -> bool {
        self.tool == Tool::Select
            && (self.selected_item(project).is_some()
                || matches!(
                    self.subject(project),
                    Subject::Instance(_) | Subject::Wire(_) | Subject::Group | Subject::Block(_)
                ))
    }

    fn subject(&self, project: &Project) -> Subject {
        if self.update.is_open() {
            return Subject::Review;
        }
        // Choose part docks as a dialog in the subject slot and Resolve
        // parts is a window, so neither is a subject of the card.
        if self.palette.is_open() && !self.palette.choosing() {
            return Subject::Place;
        }
        if !self.group.is_empty() {
            return Subject::Group;
        }
        if let Some(id) = self.selected.filter(|id| project.instance(*id).is_some()) {
            return Subject::Instance(id);
        }
        if let Some(id) = self
            .selected_wire
            .filter(|id| project.wires.iter().any(|w| w.id == *id))
        {
            return Subject::Wire(id);
        }
        if let Some(item) = self.selected_item(project) {
            return Subject::Item(item);
        }
        if let Some(id) = self
            .blocks
            .selected
            .filter(|id| project.block(*id).is_some())
        {
            return Subject::Block(id);
        }
        match self.tool {
            Tool::Place => Subject::Place,
            Tool::Wire | Tool::Junction => Subject::Wiring,
            Tool::Bus => Subject::BusTool,
            Tool::BusEntry => Subject::BusEntryTool,
            Tool::NoConnect => Subject::NoConnectTool,
            Tool::Label(tool) => Subject::LabelTool(tool),
            Tool::SheetSymbol => Subject::SheetTool,
            Tool::BlockArea => Subject::BlockTool,
            Tool::Draw(tool) => Subject::DrawTool(tool),
            Tool::Select => Subject::Sheet,
        }
    }

    pub fn header(&self, engine: &Engine) -> crate::shell::Header {
        use crate::shell::Header;
        let project = engine.project();
        match self.subject(project) {
            Subject::Review => Header::new("component", "Review change", "Review"),
            Subject::Place => Header::new("component", "Place component", "Library"),
            Subject::Instance(id) => {
                let title = project.instance(id).map_or_else(String::new, |instance| {
                    // "R1 · 10 kΩ": the first value the symbol shows.
                    let value = instances::effective_fields(&project.library, instance)
                        .unwrap_or_default()
                        .into_iter()
                        .find(|f| f.show_on_symbol)
                        .and_then(|f| f.text);
                    match value {
                        Some(value) => format!("{} · {value}", instance.designator),
                        None => instance.designator.clone(),
                    }
                });
                Header::new("component", title, "Instance")
            }
            Subject::Wire(_) => {
                let name = self
                    .selected_net(engine)
                    .and_then(|id| project.net(id))
                    .map_or_else(|| "Wire".to_owned(), |n| n.name.clone());
                Header::new("line", name, "Net")
            }
            Subject::Group => Header::new(
                "select",
                format!("{} objects", self.group.len()),
                "Selection",
            ),
            Subject::Wiring if self.tool == Tool::Junction => {
                Header::new("point", "Junction point", "Tool")
            }
            Subject::Wiring => Header::new("line", "Wire", "Tool"),
            Subject::BusTool => Header::new("line", "Bus", "Tool"),
            Subject::BusEntryTool => Header::new("line", "Bus entry", "Tool"),
            Subject::Item(item) => items_card::header(project, item),
            Subject::LabelTool(tool) => Header::new("point", tool.title(), "Tool"),
            Subject::SheetTool => Header::new("folder", "Sheet symbol", "Tool"),
            Subject::NoConnectTool => Header::new("close", "No connect", "Tool"),
            Subject::DrawTool(DrawTool::Note) => Header::new("list", "Note", "Tool"),
            Subject::DrawTool(DrawTool::Line) => Header::new("line", "Line", "Tool"),
            Subject::DrawTool(DrawTool::Rect) => Header::new("rect", "Rectangle", "Tool"),
            Subject::Block(id) => {
                let name = project
                    .block(id)
                    .map_or_else(|| "Block".to_owned(), |b| b.name.clone());
                Header::new("rect", name, "Block")
            }
            Subject::BlockTool => {
                let title = if self.blocks.redraw_block.is_some() {
                    "Redraw block"
                } else {
                    "Block"
                };
                Header::new("rect", title, "Tool")
            }
            Subject::Sheet => Header::new("sketch", "Sheet", "Schematic"),
        }
    }

    /// The Properties card of the current subject: header, the subject's
    /// identity (the body scroll resets when it changes), whether it has a
    /// pinned footer and its issue slot.
    fn inspector_card(&mut self, engine: &Engine) -> Inspector {
        let subject = self.subject(engine.project());
        Inspector {
            header: self.header(engine),
            subject: egui::Id::unique(("schematic-card", subject)),
            footer: matches!(
                subject,
                Subject::Instance(_)
                    | Subject::Wire(_)
                    | Subject::Item(_)
                    | Subject::Group
                    | Subject::Block(_)
            ),
            issues: self.issue_slot(engine, subject),
        }
    }

    /// Project the issue slot from `reports`, the window's one report of
    /// every area, which the Issues surface shares.
    pub fn share_reports(&mut self, reports: crate::issue_reports::SharedReports) {
        self.reports = reports;
        self.slot = None;
    }

    /// The issue slot of `subject`: what `project.issues` counts on it in
    /// the Schematic area ("on R1", "on N3", "in the schematic"), projected
    /// from the one report of every area ([`crate::issue_reports`]) and
    /// kept until that report or the subject changes. Subjects that are
    /// commands have no slot, nor any before the first report.
    fn issue_slot(&mut self, engine: &Engine, subject: Subject) -> Option<IssueSlot> {
        let Some(crate::issues::Answer::Report(whole)) = self.reports.latest(engine) else {
            return None;
        };
        let document = crate::issue_reports::view_key(&whole, engine);
        if let Some((at, cached, slot)) = &self.slot
            && *at == document
            && *cached == subject
        {
            return slot.clone();
        }
        let project = engine.project();
        let (scope, label) = match subject {
            Subject::Instance(id) => (
                IssueScope::Selection {
                    objects: vec![ObjectRef::Instance { id }],
                },
                project.instance(id).map(|i| format!("on {}", i.designator)),
            ),
            Subject::Wire(_) => {
                let net = self.selected_net(engine).and_then(|id| project.net(id));
                (
                    IssueScope::Selection {
                        objects: net
                            .map(|n| ObjectRef::Net { id: n.id })
                            .into_iter()
                            .collect(),
                    },
                    net.map(|n| format!("on {}", n.name)),
                )
            }
            Subject::Item(item) => {
                let objects = self.selected_item_refs(project);
                let label = (!objects.is_empty())
                    .then(|| format!("on {}", items_card::header(project, item).title));
                (IssueScope::Selection { objects }, label)
            }
            Subject::Block(id) => {
                let block = project.block(id);
                let objects = block
                    .map(|b| {
                        b.members
                            .iter()
                            .map(|&m| ObjectRef::Instance { id: m })
                            .collect()
                    })
                    .unwrap_or_default();
                let label = block.map(|b| format!("on {}", b.name));
                (IssueScope::Selection { objects }, label)
            }
            Subject::Sheet => (
                IssueScope::Area {
                    area: IssueArea::Schematic,
                },
                // Every sheet's: the Schematic area, which Schematic only lists.
                Some("in the schematic".to_owned()),
            ),
            _ => (IssueScope::All, None),
        };
        let slot = label.map(|label| {
            let report = whole.scoped(&scope, project);
            // The slot counts what the Schematic's Issues show for it.
            let mut counts = IssueCounts::default();
            for row in report
                .rows
                .iter()
                .filter(|r| r.area == IssueArea::Schematic)
            {
                let count = match row.severity {
                    Severity::Error => &mut counts.error,
                    Severity::Warning => &mut counts.warning,
                    Severity::ToDo => &mut counts.to_do,
                    Severity::Info => &mut counts.info,
                };
                *count = count.saturating_add(1);
            }
            IssueSlot {
                counts,
                label,
                whole: subject == Subject::Sheet,
            }
        });
        self.slot = Some((document, subject, slot.clone()));
        slot
    }

    /// Turn or mirror the selected occurrence on the sheet about its origin:
    /// one `symbol.orient_unit`. `None` without a selected occurrence or
    /// while a change is reviewed.
    fn arranged(&self, project: &Project, action: Arrange) -> Option<Operation> {
        if self.update.is_open() || self.tool != Tool::Select {
            return None;
        }
        let o = self
            .selected_occurrence
            .and_then(|o| project.occurrence(o))?;
        let (rotation, mirror) = match action {
            Arrange::Rotate => schematic::rotated_on_sheet(o.rotation, o.mirror),
            Arrange::Mirror => schematic::mirrored_on_sheet(o.rotation, o.mirror),
        };
        operation(SchematicCommand::OrientUnit {
            occurrence: o.id,
            rotation,
            mirror,
        })
    }

    pub fn fit(&mut self) {
        self.fit_requested = true;
    }

    pub fn selected_instance(&self) -> Option<Id> {
        self.selected
    }

    /// The selected label, sheet symbol (with its pins) or sheet pin, as
    /// the objects issues name, for the Selection scope and the item's
    /// issue slot. A drawing is never electrical: nothing.
    pub fn selected_item_refs(&self, project: &Project) -> Vec<ObjectRef> {
        match self.selected_item(project) {
            Some(Item::Label(id)) => vec![ObjectRef::Label { id }],
            Some(Item::SheetSymbol(id)) => std::iter::once(ObjectRef::SheetSymbol { id })
                .chain(
                    project
                        .sheet_symbol(id)
                        .into_iter()
                        .flat_map(|s| &s.pins)
                        .map(|p| ObjectRef::SheetPin { id: p.id }),
                )
                .collect(),
            Some(Item::SheetPin(id)) => vec![ObjectRef::SheetPin { id }],
            Some(Item::Drawing(_) | Item::Bus(_) | Item::BusEntry(_)) | None => Vec::new(),
        }
    }

    /// The net of the selected wire, label or sheet pin.
    pub fn selected_net(&self, engine: &Engine) -> Option<Id> {
        let project = engine.project();
        if let Some(Item::Label(_) | Item::SheetPin(_)) = self.item {
            return self.highlighted_net();
        }
        let wire = self.selected_wire?;
        if self.nets_revision == Some(engine.revision()) {
            self.wire_nets.get(&wire).copied()
        } else {
            sparksmith_core::nets::wire_nets_in(project, self.path.as_ref())
                .get(&wire)
                .copied()
        }
    }

    /// Select an instance from outside the canvas (the Browser), showing
    /// the sheet of its first unit.
    pub fn select_instance(&mut self, id: Option<Id>, project: &Project) {
        let binding = id.and_then(|id| project.sheet_binding(id));
        let local = binding.map(|(_, id)| id).or(id);
        let unit = local.and_then(|id| project.occurrences_of(id).next());
        self.switch_sheet(unit.map(|o| o.sheet), project);
        self.set_path(binding.map(|(u, _)| u.path.clone()));
        self.select(id, unit.map(|o| o.id), project);
        self.tool = Tool::Select;
    }

    /// Select a net through its first wire.
    pub fn select_net(&mut self, net: Id, project: &Project) {
        let wire = sparksmith_core::nets::wire_of_net(project, net);
        self.switch_sheet(wire.map(|(_, s, _)| s), project);
        self.set_path(wire.and_then(|(_, _, p)| p.cloned()));
        self.select(None, None, project);
        self.selected_wire = wire.map(|(id, _, _)| id);
        self.tool = Tool::Select;
    }

    /// Select an instance, through one of its occurrences when given.
    fn select(&mut self, id: Option<Id>, occurrence: Option<Id>, project: &Project) {
        if self.selected != id {
            self.refused = None;
            self.all_members = false;
        }
        self.selected = id;
        self.selected_occurrence = occurrence
            .or_else(|| id.and_then(|id| project.occurrences_of(id).next().map(|o| o.id)));
        self.selected_wire = None;
        self.group = Default::default();
        self.group_drag = None;
        self.item = None;
        self.item_drag = None;
        self.item_preview = None;
        self.blocks.selected = None;
        self.blocks.drag = None;
        if self.draft_id != id {
            if let Some(instance) = id.and_then(|id| project.instance(id)) {
                self.draft_reference = instance.designator.clone();
                self.draft_companion =
                    instance_card::format_companion_target(project, instance.companion_of);
                self.draft_fields = shown_fields(project, instance);
            }
            self.draft_id = id;
        }
        if let Some(o) = self.selected_occurrence.and_then(|o| project.occurrence(o)) {
            self.draft_position = o.position.to_mm_f64();
            self.draft_rotation = o.rotation;
            self.draft_mirror = o.mirror;
        }
    }

    /// Unit states of the selected instance, read from `component.inspect`.
    fn report(&mut self, engine: &Engine) -> Option<&InstanceReport> {
        let instance = self.selected?;
        let fresh = self
            .report
            .as_ref()
            .is_some_and(|(revision, id, _)| *revision == engine.revision() && *id == instance);
        if !fresh {
            self.report = match engine.query(Query::InspectInstance { instance }) {
                Ok(QueryResult::Instance(report)) => Some((engine.revision(), instance, *report)),
                _ => None,
            };
        }
        self.report.as_ref().map(|(_, _, report)| report)
    }

    /// The Properties card's regions in one body, for tests that drive
    /// the card without the column: the body, then the issue slot and the
    /// footer actions at its end.
    #[cfg(test)]
    pub fn inspector(&mut self, ui: &mut egui::Ui, engine: &Engine) -> Option<Operation> {
        let card = self.inspector_card(engine);
        let mut output = self.card_region(ui, engine, Region::Body);
        let slot = card.issues.unwrap_or_default();
        kit::issue_line(ui, &slot.counts, &slot.label);
        if card.footer {
            kit::rule(ui);
            kit::actions(ui, |ui| {
                output = output
                    .take()
                    .or(self.card_region(ui, engine, Region::Footer));
            });
        }
        output
    }

    /// One region of the Properties card: the scrolling body or the pinned
    /// footer (object actions; never Apply).
    fn card_region(
        &mut self,
        ui: &mut egui::Ui,
        engine: &Engine,
        region: Region,
    ) -> Option<Operation> {
        match region {
            Region::Body => self.body(ui, engine),
            Region::Footer => self.footer(ui, engine),
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, engine: &Engine) -> Option<Operation> {
        self.refresh_connectivity(engine);
        if let Some(operation) = self.update.show(ui, engine) {
            return Some(operation);
        }
        if self.update.is_open() {
            return None;
        }
        let project = engine.project();
        if self.observed_revision != Some(engine.content_revision()) {
            self.draft_id = None;
            if self.selected.is_some() {
                let occurrence = self
                    .selected_occurrence
                    .filter(|o| project.occurrence(*o).is_some());
                self.select(self.selected, occurrence, project);
            }
            self.observed_revision = Some(engine.content_revision());
        }
        self.say_purchasing(ui.ctx(), project);
        if self
            .component
            .is_none_or(|c| project.library.component(c).is_none())
        {
            self.component = project
                .library
                .components
                .last()
                .map(|c| ComponentRef::new(c.id, c.revision));
        }
        if self
            .selected
            .is_some_and(|id| project.instance(id).is_none())
        {
            self.select(None, None, project);
        }
        match self.subject(project) {
            Subject::Review => None,
            Subject::Place => {
                if self.palette.is_open() {
                    let _ = self.palette.preview(ui, engine);
                } else {
                    self.place_section(ui, engine);
                }
                None
            }
            Subject::Instance(id) => {
                let instance = project.instance(id)?;
                self.instance_sections(ui, engine, instance)
            }
            Subject::Wire(id) => {
                let wire = project.wires.iter().find(|w| w.id == id)?;
                self.net_section(ui, engine, wire)
            }
            Subject::Group => {
                self.group_section(ui, project);
                None
            }
            Subject::Wiring => {
                self.wiring_section(ui, project);
                None
            }
            Subject::BusTool => {
                self.bus_tool_section(ui, project);
                None
            }
            Subject::BusEntryTool => {
                self.bus_entry_tool_section(ui, project);
                None
            }
            Subject::Item(item) => self.item_section(ui, engine, item),
            Subject::LabelTool(tool) => {
                self.label_tool_section(ui, project, tool);
                None
            }
            Subject::SheetTool => {
                self.sheet_tool_section(ui, project);
                None
            }
            Subject::NoConnectTool => {
                no_connect::section(ui);
                None
            }
            Subject::DrawTool(tool) => {
                self.draw_tool_section(ui, tool);
                None
            }
            Subject::Block(id) => {
                let block = project.block(id)?.clone();
                self.block_section(ui, engine, &block)
            }
            Subject::BlockTool => self.block_tool_section(ui, engine),
            Subject::Sheet => self.sheet_section(ui, engine),
        }
    }

    /// The pinned footer's object actions: Remove… for an instance,
    /// Disconnect wire… for a wire. Both open the update review.
    fn footer(&mut self, ui: &mut egui::Ui, engine: &Engine) -> Option<Operation> {
        let change = match self.subject(engine.project()) {
            Subject::Instance(instance) => ui_kit::button(ui, "Remove…", Button::Normal)
                .on_hover_text(
                    "Review what removing it changes on the schematic, the PCB and its tracks",
                )
                .clicked()
                .then_some(Change::Instance {
                    edit: InstanceChange::Remove { instance },
                }),
            Subject::Wire(wire) => ui_kit::button(ui, "Disconnect wire…", Button::Normal)
                .on_hover_text("Review what disconnecting it changes before it applies")
                .clicked()
                .then_some(Change::Schematic {
                    command: SchematicCommand::Disconnect { wire },
                }),
            Subject::Item(item) => {
                return ui_kit::button(ui, "Remove", Button::Normal)
                    .on_hover_text("Remove it; wires through it stay joined")
                    .clicked()
                    .then(|| self.remove_item(engine, item))
                    .flatten();
            }
            Subject::Group => return self.group_footer(ui, engine),
            Subject::Block(id) => {
                let block = engine.project().block(id)?.clone();
                return self.block_footer(ui, engine, &block);
            }
            _ => None,
        }?;
        self.stage_update(engine, change)
    }

    /// After a property commit: a To do toast when it left the instance's
    /// purchasing unresolved, with Undo.
    fn say_purchasing(&mut self, ctx: &egui::Context, project: &Project) {
        let Some((id, before)) = self.purchasing_watch.take() else {
            return;
        };
        if before != PurchasingState::Resolved {
            return;
        }
        if let Some(instance) = project.instance(id)
            && sparksmith_core::completeness::purchasing(project, instance).state
                == PurchasingState::Unresolved
        {
            crate::kit::toast::post(
                ctx,
                crate::kit::severity::Level::ToDo,
                format!("Purchasing unresolved for {}", instance.designator),
                vec![crate::kit::toast::ToastAction::Undo],
            );
        }
    }

    pub fn canvas(&mut self, ui: &mut egui::Ui, engine: &Engine) -> Option<Operation> {
        self.refresh_connectivity(engine);
        self.say_notices(ui.ctx(), engine);
        self.say_join(ui.ctx(), engine);
        self.resume_wire(engine);
        self.resolve_window(ui.ctx(), engine);
        let project = engine.project();
        let t = Tokens::get();
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        // Named for screen readers and UI automation, which find the sheet
        // by this name and its bounds.
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Canvas, true, "Schematic"));
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return None;
        }
        self.hover_card.begin(ui.ctx());
        crate::kit::tool_cursor(ui, &response, self.tool != Tool::Select);
        // The sheet is drawn in all of `rect`, under the docked cards; the
        // view centres on, and fits into, the part they leave clear.
        let clear = crate::shell::canvas_clear(ui.ctx(), rect);
        self.view = clear.size();
        self.clear = clear;
        if self.fit_requested {
            let mut bounds = Rect::NOTHING;
            // The page and everything on the active sheet, with sheet y
            // flipped to screen orientation.
            if let Some(extent) = self.sheet_extent(project) {
                bounds = Rect::from_min_max(
                    pos2(extent.min[0] as f32, -extent.max[1] as f32),
                    pos2(extent.max[0] as f32, -extent.min[1] as f32),
                );
            }
            if bounds.is_finite() {
                bounds = bounds.expand(5.0);
                // Above the navigation bar's band, so the Fit button never
                // sits on the title block at the page's foot.
                let band = crate::navigation::bar_band().min(clear.height() / 2.0);
                self.scale = (clear.width() / bounds.width())
                    .min((clear.height() - band) / bounds.height())
                    .clamp(SCALE_MIN, SCALE_MAX);
                self.pan = -bounds.center().to_vec2() * self.scale - Vec2::new(0.0, band / 2.0);
            } else {
                self.pan = Vec2::ZERO;
                self.scale = 12.0;
            }
            self.fit_requested = false;
        }
        if let Some(bounds) = self.frame_request.take() {
            self.frame_bounds(bounds, clear);
        }
        let mut output = None;
        // The wheel and a pinch zoom about the pointer; two fingers pan.
        let wheel = self.trackpad.read(ui, false);
        if response.contains_pointer() && wheel.moves() {
            self.pan += wheel.pan;
            let old_scale = self.scale;
            self.scale = (self.scale * wheel.scale_factor()).clamp(SCALE_MIN, SCALE_MAX);
            if let Some(pointer) = response.hover_pos() {
                let relative = pointer - clear.center();
                self.pan = relative - (relative - self.pan) * (self.scale / old_scale);
            }
        }
        if response.dragged_by(egui::PointerButton::Middle) {
            self.pan += ui.input(|i| i.pointer.delta());
        }
        if !self.palette.is_open()
            && !self.update.is_open()
            && !ui.ctx().egui_wants_keyboard_input()
            && !ui.ctx().any_popup_open()
            && crate::keys::pressed(ui.ctx(), "schematic.place")
        {
            self.select(None, None, project);
            self.tool = Tool::Place;
            self.wire = None;
            self.palette.open();
        }
        // A selected label turns with Cmd/Ctrl+R; Delete removes the
        // selected label, sheet symbol, pin or drawing.
        if !self.palette.is_open()
            && !self.update.is_open()
            && !ui.ctx().egui_wants_keyboard_input()
            && let Some(item) = self.selected_item(project)
        {
            if matches!(item, Item::Label(_)) && crate::keys::pressed(ui.ctx(), "schematic.rotate")
            {
                output = self.rotated_item(project).or(output);
            }
            if crate::keys::pressed(ui.ctx(), "schematic.delete") {
                output = self.remove_item(engine, item);
            }
        }
        // Delete or Backspace on a selected part, wire or block.
        if self.tool == Tool::Select
            && !self.palette.is_open()
            && !self.update.is_open()
            && !ui.ctx().egui_wants_keyboard_input()
        {
            match self.subject(project) {
                Subject::Instance(instance)
                    if crate::keys::pressed(ui.ctx(), "schematic.delete") =>
                {
                    let change = Change::Instance {
                        edit: InstanceChange::Remove { instance },
                    };
                    output = self.stage_update(engine, change).or(output);
                }
                Subject::Block(id) if crate::keys::pressed(ui.ctx(), "schematic.delete") => {
                    output = Some(Operation::Block(
                        sparksmith_core::instances::blocks::BlockCommand::Delete { ids: vec![id] },
                    ));
                }
                _ => {}
            }
        }
        // Delete on the selected path removes its picked corner, else the
        // whole path through the disconnect review; ⇧Delete splits it.
        if self.tool == Tool::Select
            && !self.palette.is_open()
            && !self.update.is_open()
            && !ui.ctx().egui_wants_keyboard_input()
            && let Subject::Wire(wire) = self.subject(project)
            && let Some(op) = self.path_keys(ui.ctx(), engine, wire)
        {
            output = Some(op);
        }
        // Delete on a group opens the review that lists all of it.
        if self.tool == Tool::Select
            && !self.palette.is_open()
            && !self.update.is_open()
            && !ui.ctx().egui_wants_keyboard_input()
            && !self.group.is_empty()
            && crate::keys::pressed(ui.ctx(), "schematic.delete")
        {
            output = self.remove_group(engine).or(output);
        }
        // Cmd/Ctrl+R and Shift+X as in the Component editor's symbol canvas.
        if !self.palette.is_open() && !ui.ctx().egui_wants_keyboard_input() {
            for (id, action) in [
                ("schematic.rotate", Arrange::Rotate),
                ("schematic.mirror", Arrange::Mirror),
            ] {
                if self.can_arrange(project)
                    && crate::keys::pressed(ui.ctx(), id)
                    && let Some(op) = self.arranged_selection(engine, action)
                {
                    output = Some(op);
                }
            }
        }
        // The palette owns Esc, arrows and Enter while it is open.
        let made = self.settle_template(ui.ctx(), engine);
        let placeable = |c: ComponentRef| first_choices(project, c).is_some();
        let chosen = self.palette.show(ui, clear, engine, &placeable);
        if chosen.is_some() {
            self.template_armed = None;
            self.place_values.clear();
        }
        match chosen {
            Some(PaletteAction::Place {
                component,
                physical,
                keep_open,
            }) => {
                if let Some((request, unit)) = choices_for(project, component, physical)
                    && let Some(position) = sheet_nm(self.drop_point(
                        project,
                        unit,
                        clear,
                        engine.drafts().grid.symbol_mm(),
                    ))
                {
                    output = Some(Operation::Instance(InstanceCommand::Place(NewInstance {
                        sheet: Some(self.sheet),
                        position: Some(position),
                        ..request
                    })));
                }
                self.component = Some(component);
                self.physical = physical;
                if !keep_open {
                    self.tool = Tool::Select;
                }
            }
            Some(PaletteAction::Pick {
                component,
                physical,
            }) => {
                self.component = Some(component);
                self.physical = physical;
                self.tool = Tool::Place;
            }
            Some(PaletteAction::Assign { instances, part }) => {
                output = Some(resolve_parts::assign(instances, Some(part)));
            }
            Some(PaletteAction::UpdateAndAssign {
                instances,
                part,
                target,
            }) => {
                output = self.stage_update(
                    engine,
                    resolve_parts::update_and_assign(instances, part, target),
                );
            }
            Some(PaletteAction::FromTemplate { hit, query }) => {
                let request = crate::generators::MakeRequest::of_preset(&hit);
                self.choose_made(ui.ctx(), engine, &hit.standing, request, query);
            }
            Some(PaletteAction::Generic(candidate)) => {
                let request = crate::generators::MakeRequest::of_candidate(&candidate);
                let query = self.palette.query().to_owned();
                self.choose_made(ui.ctx(), engine, &candidate.standing, request, query);
            }
            Some(PaletteAction::Close) => self.tool = Tool::Select,
            Some(PaletteAction::PlaceInSchematic(_)) | None => {}
        }
        if made.is_some() {
            output = made;
        }
        if let Some(op) = self.wire_keys(ui.ctx(), engine) {
            output = Some(op);
        }
        if let Some(op) = self.block_tool_keys(ui.ctx(), engine) {
            output = Some(op);
        }
        if crate::keys::pressed(ui.ctx(), "schematic.cancel") {
            if self.tool == Tool::Place
                && let Some(revision) = self.template_armed.take()
                && engine.still_at(revision)
            {
                self.template_undo = Some(revision);
                self.component = None;
            }
            self.place_values.clear();
            self.wire = None;
            self.tool = Tool::Select;
            self.drag = None;
            self.preview = None;
            self.draw_from = None;
            self.rect_from = None;
            self.item_drag = None;
            self.item_preview = None;
            self.group_drag = None;
            self.box_from = None;
            self.path_drag = None;
            self.blocks.clear_draft();
            self.blocks.drag = None;
        }
        let origin = clear.center() + self.pan;
        let scale = self.scale;
        let view = symbol_view::View { origin, scale };
        let screen = |p: Point| view.screen(p);
        // Occurrence origins snap to the symbol grid, so on-grid pins land
        // on it too.
        let grid = engine.drafts().grid.symbol_mm();
        let world = |p: Pos2| snap(view.world(p), grid);
        self.pointer = response.hover_pos().map(world);
        let painter = ui.painter_at(rect);
        let dark = sparksmith_ui::theme::is_dark();
        // P2-5: Crisp #f8fafc drafting sheet surface in Light mode for strong symbol/wire contrast.
        let sheet_bg = if dark {
            t.viewport_bottom
        } else {
            egui::Color32::from_rgb(0xf8, 0xfa, 0xfc)
        };
        let dot_color = if dark {
            t.grid
        } else {
            egui::Color32::from_rgb(0xd4, 0xdc, 0xe6)
        };
        painter.rect_filled(rect, 0, sheet_bg);
        let mut step = 5.0 * scale;
        if step.is_finite() && step > 0.0 {
            const GRID_MIN_PX: f32 = 10.0;
            const GRID_MAX_DOTS: usize = 40_000;
            while step < GRID_MIN_PX {
                step *= 2.0;
            }
            let cols = (rect.width().max(0.0) / step).ceil() as usize + 1;
            let rows = (rect.height().max(0.0) / step).ceil() as usize + 1;
            if cols.saturating_mul(rows) <= GRID_MAX_DOTS {
                let start = pos2(
                    rect.left() + (origin.x - rect.left()).rem_euclid(step),
                    rect.top() + (origin.y - rect.top()).rem_euclid(step),
                );
                let mut x = start.x;
                while x < rect.right() {
                    let mut y = start.y;
                    while y < rect.bottom() {
                        painter.circle_filled(pos2(x, y), 0.8, dot_color);
                        y += step;
                    }
                    x += step;
                }
            }
        }
        // The page frame, labels, ports, sheet symbols and furniture.
        self.paint_scene(&painter, view, project);
        // Translucent tints and dash-dot borders of schematic blocks under wires & symbols.
        self.paint_block_regions(&painter, view, project);

        let mut pin_hits = Vec::new();
        // Each pin's drawn line on screen: (terminal, connection end, line end).
        let mut pin_lines: Vec<(Endpoint, Pos2, Pos2)> = Vec::new();
        let mut body_hits = Vec::new();
        let removing = self.update.marks().map(|m| m.removed).unwrap_or_default();
        let mut hit_wire = None;
        // The net being wired from or the selected wire's net.
        let selected_net: Option<Id> = match self.wire.as_ref().map(|d| d.from) {
            Some(target) => self.target_net(project, target),
            None => self.highlighted_net(),
        };
        let wire_active = |id: Id| {
            self.selected_wire == Some(id)
                || self.group.wires.contains(&id)
                || selected_net.is_some_and(|n| self.wire_nets.get(&id) == Some(&n))
        };
        // Each drawn wire's screen path, for picking a wire or a point on it.
        let mut wire_paths: Vec<(Id, path_edit::ScreenPath)> =
            Vec::with_capacity(project.wires.len());
        for wire in &project.wires {
            if wire.sheet != self.sheet {
                continue;
            }
            if let Some(mut path) = schematic::wire_vertices(project, wire) {
                // A dragged unit, label or sheet symbol moves the ends, and
                // the path follows as the move will store it.
                if let (Some(first), Some(last)) =
                    (path.first().map(|v| v.at), path.last().map(|v| v.at))
                {
                    let ends = (
                        self.preview_end(project, wire.from, first),
                        self.preview_end(project, wire.to, last),
                    );
                    if ends != (first, last) {
                        path = schematic::wire_edit::follow(&path, ends.0, ends.1);
                    }
                }
                if let Some(moved) = self.group_drag.as_ref().and_then(|d| d.wire(wire.id)) {
                    path.clone_from(moved);
                }
                if let Some(moved) = self.block_drag_wire(wire.id) {
                    path.clone_from(moved);
                }
                // A dragged corner, free end or segment: what it will store.
                if let Some(drag) = self.path_drag.as_ref().filter(|d| d.wire == wire.id) {
                    path.clone_from(&drag.now);
                }
                // A label sitting on its pin's end leaves its wire no length.
                if path.windows(2).all(|s| s[0].at == s[1].at) {
                    continue;
                }
                let points = path_edit::ScreenPath::new(&path, scale, &screen);
                let active = wire_active(wire.id);
                painter.add(egui::Shape::line(
                    points.drawn.clone(),
                    Stroke::new(
                        if active { 2.5 } else { 1.5 },
                        if active { t.accent } else { t.form_success },
                    ),
                ));
                if response.clicked()
                    && self.tool == Tool::Select
                    && let Some(p) = response.interact_pointer_pos()
                    && points.distance(p) < WIRE_HIT_PX
                {
                    hit_wire = Some(wire.id);
                }
                wire_paths.push((wire.id, points));
            }
        }
        // Solid dots where three or more conductors meet, derived by core.
        let radius = dot_radius(scale);
        let mut junction_hits = Vec::new();
        for (end, at) in &self.dots {
            if self.dot_sheets.get(end) != Some(&self.sheet) {
                continue;
            }
            let p = screen(self.preview_end(project, *end, *at));
            let active = project.wires_at(*end).any(|w| wire_active(w.id));
            painter.circle_filled(p, radius, if active { t.accent } else { t.form_success });
        }
        for junction in project.junctions.iter().filter(|j| j.sheet == self.sheet) {
            junction_hits.push((
                WireEnd::junction(junction.id),
                screen(junction.position.to_mm_f64()),
            ));
        }
        let point_hits: Vec<(WireTarget, Pos2)> = self
            .point_targets(project)
            .into_iter()
            .chain(self.free_targets(project))
            .map(|(target, p)| (target, screen(p)))
            .collect();
        if self.tool == Tool::Place
            && let Some(component) = self.component
            && self
                .ghost
                .as_ref()
                .is_none_or(|(c, revision, _)| *c != component || *revision != engine.revision())
        {
            self.ghost = ghost_unit(project, component).map(|u| (component, engine.revision(), u));
        }
        let m = symbol_view::metric(&painter);
        let tolerance = f64::from(HIT_PX / scale);
        let placed_units = Arc::clone(&self.placed);
        // The sheet area in view, with a margin for pin markers and strokes;
        // occurrences wholly outside it are neither drawn nor picked.
        let visible = Bounds::point(view.world(rect.left_bottom()))
            .including(view.world(rect.right_top()))
            .inflated(f64::from(12.0 / scale.max(f32::EPSILON)));
        // Parts the active assembly variant leaves off are drawn dimmed.
        let active = project.variants.active();
        let not_fitted: BTreeSet<Id> = project
            .instances
            .iter()
            .filter(|i| !sparksmith_core::instances::variants::population(i, active).is_populated())
            .map(|i| i.id)
            .collect();
        for occurrence in project.occurrences.iter().filter(|o| o.sheet == self.sheet) {
            let Some(placed) = placed_units.get(&occurrence.id) else {
                continue;
            };
            // A dragged occurrence is drawn and picked at its preview.
            let dragged = self
                .group_drag
                .as_ref()
                .filter(|_| self.group.instances.contains(&occurrence.instance))
                .map(group::GroupDrag::by)
                .or_else(|| self.block_drag_instance_delta(occurrence.instance))
                .unwrap_or([0.0, 0.0]);
            let delta =
                self.preview
                    .filter(|(id, _)| *id == occurrence.id)
                    .map_or(dragged, |(_, p)| {
                        let o = occurrence.position.to_mm_f64();
                        [p[0] - o[0], p[1] - o[1]]
                    });
            if let Some(b) = self.placed_bounds.get(&occurrence.id) {
                let moved = Bounds {
                    min: [b.min[0] + delta[0], b.min[1] + delta[1]],
                    max: [b.max[0] + delta[0], b.max[1] + delta[1]],
                };
                if !moved.intersects(&visible) {
                    continue;
                }
            }
            let view = symbol_view::View {
                origin: screen(delta),
                scale,
            };
            // Picking uses the cached resolved drawing, so what is drawn
            // is what is picked and nothing re-resolves per frame.
            let physical = self
                .path
                .as_ref()
                .and_then(|p| project.sheet_use(p))
                .and_then(|u| u.parts.get(&occurrence.instance))
                .copied()
                .unwrap_or(occurrence.instance);
            body_hits.push((physical, occurrence.id, placed, delta));
            // A review that removes the instance previews the result: the
            // symbol is dimmed, not drawn as selected.
            let removed = removing.contains(&physical);
            let selected = !removed
                && (self.selected == Some(physical)
                    || self.group.instances.contains(&occurrence.instance));
            let off = not_fitted.contains(&physical);
            let dim = |c: egui::Color32| {
                if removed {
                    c.gamma_multiply(0.3)
                } else if off {
                    c.gamma_multiply(NOT_FITTED_OPACITY)
                } else {
                    c
                }
            };
            symbol_view::paint(
                &painter,
                view,
                placed,
                symbol_view::Ink {
                    stroke: dim(if selected { t.accent } else { t.text }),
                    body: t.panel,
                    text: dim(if selected { t.accent } else { t.text }),
                    pin: dim(t.form_success),
                    pin_text: dim(t.text_dim),
                },
            );
            let overlay_context = self
                .show_pin_badges
                .then(|| {
                    let inst = project
                        .instance(physical)
                        .or_else(|| project.drawing_instance(physical))?;
                    let comp = &project.library.component(inst.component)?.definition;
                    let res = instances::function_resolution(&project.library, inst).ok();
                    Some((comp, res))
                })
                .flatten();
            for pin in &placed.pins {
                let endpoint = Endpoint {
                    instance: occurrence.instance,
                    terminal: pin.terminal,
                };
                let p = view.screen(pin.end);
                if self.wire.as_ref().map(|d| d.from) == Some(WireTarget::Terminal(endpoint)) {
                    painter.circle_stroke(p, 5.0, Stroke::new(1.5, t.accent));
                } else {
                    paint_pin_mark(
                        &painter,
                        view,
                        pin,
                        self.pin_marks
                            .get(&Endpoint {
                                instance: physical,
                                ..endpoint
                            })
                            .copied()
                            .unwrap_or(PinMark::ToDo),
                        dim,
                    );
                }
                if let Some((comp, ref res)) = overlay_context
                    && let Some(term) = comp.terminal(pin.terminal)
                {
                    let active_fn = res
                        .as_ref()
                        .and_then(|r| r.active(pin.terminal))
                        .map(|a| a.function);
                    let badges = pin_badges::derive_pin_badges(comp, term, active_fn);
                    pin_badges::paint_pin_overlay_badges(&painter, view, pin, &badges, &t);
                }
                pin_hits.push((endpoint, p));
                pin_lines.push((endpoint, p, view.screen(pin.line_end)));
            }
        }
        // The topmost occurrence whose drawing core hits under `p`.
        let body_at = |p: Pos2| {
            body_hits
                .iter()
                .rev()
                .find(|(_, _, placed, delta)| {
                    let [x, y] = view.world(p);
                    placed
                        .hit([x - delta[0], y - delta[1]], tolerance, m)
                        .is_some()
                })
                .map(|(id, occurrence, _, _)| (*id, *occurrence))
        };
        let wiring = matches!(self.tool, Tool::Wire | Tool::Label(_)) && !self.palette.is_open();
        // Where a Wire tool click at `pointer` lands: a pin end, then a
        // junction, then a point on a wire's path (snapped to the grid when
        // that stays on the wire), with its screen position.
        // A point on the nearest wire's path under `pointer`, snapped to the
        // grid when that stays on the wire.
        let wire_point_at = |pointer: Pos2| -> Option<(WireTarget, Pos2)> {
            let (wire, _) = wire_paths
                .iter()
                .map(|(id, path)| (*id, path.distance(pointer)))
                .filter(|(_, d)| *d < WIRE_HIT_PX)
                .min_by(|a, b| a.1.total_cmp(&b.1))?;
            let at = path_edit::on_wire_snapped(project, wire, view.world(pointer), grid)?;
            Some((
                WireTarget::OnWire(WirePoint {
                    wire,
                    at: sheet_nm(at)?,
                }),
                screen(at),
            ))
        };
        // The junction point under `pointer`, for the Junction tool.
        let junction_at = |pointer: Pos2| {
            junction_hits
                .iter()
                .filter(|(_, p)| p.distance(pointer) < SNAP_PX)
                .min_by(|a, b| a.1.distance(pointer).total_cmp(&b.1.distance(pointer)))
                .and_then(|(e, p)| Some((e.junction_id()?, *p)))
        };
        // The label drawn under the pointer: its connection point may be
        // away from its drawing (a port on a pin stands off on a leader).
        let ends_on_label = matches!(
            self.path_drag.as_ref().map(|d| d.grab),
            Some(path_edit::Grab::End(_))
        );
        let label_under = if wiring || ends_on_label {
            response
                .interact_pointer_pos()
                .or(response.hover_pos())
                .and_then(|p| self.label_target_at(project, view.world(p), tolerance))
                .map(|(target, p)| (target, screen(p)))
        } else {
            None
        };
        // The nearest connection point within the snap radius, a pin end
        // winning a tie.
        let point_at = |pointer: Pos2| -> Option<(WireTarget, Pos2)> {
            let points = pin_hits
                .iter()
                .map(|(e, p)| (WireTarget::Terminal(*e), *p, 0))
                .chain(
                    junction_hits
                        .iter()
                        .map(|(e, p)| (WireTarget::from(*e), *p, 1)),
                )
                .chain(point_hits.iter().map(|(target, p)| (*target, *p, 1)));
            points
                .filter(|(_, p, _)| p.distance(pointer) < SNAP_PX)
                .min_by(|a, b| {
                    a.1.distance(pointer)
                        .total_cmp(&b.1.distance(pointer))
                        .then(a.2.cmp(&b.2))
                })
                .map(|(target, p, _)| (target, p))
        };
        let target_at = |pointer: Pos2| -> Option<(WireTarget, Pos2)> {
            // A connection point; else a pin whose drawn line is under the
            // pointer, landing on its connection end; else a label's
            // drawing, landing on its connection point.
            point_at(pointer)
                .or_else(|| {
                    pin_lines
                        .iter()
                        .map(|(e, end, line_end)| {
                            (e, end, segment_distance(pointer, *end, *line_end))
                        })
                        .filter(|(_, _, d)| *d < WIRE_HIT_PX)
                        .min_by(|a, b| a.2.total_cmp(&b.2))
                        .map(|(e, end, _)| (WireTarget::Terminal(*e), *end))
                })
                .or(label_under)
                .or_else(|| wire_point_at(pointer))
        };
        if let Some(pointer) = response.hover_pos() {
            let hit = pin_hits
                .iter()
                .filter(|(_, p)| p.distance(pointer) < PIN_HIT_PX)
                .min_by(|a, b| a.1.distance(pointer).total_cmp(&b.1.distance(pointer)));
            let landing = if wiring {
                target_at(pointer)
            } else if self.tool == Tool::Junction {
                junction_at(pointer)
                    .map(|(j, p)| (WireTarget::from(WireEnd::junction(j)), p))
                    .or_else(|| wire_point_at(pointer))
            } else {
                None
            };
            if let Some((_, p)) = landing {
                // The snap marker: a ring around, and a dot on, exactly
                // where the wire end will land.
                painter.circle_stroke(p, SNAP_MARKER_PX, Stroke::new(1.5, t.accent));
                painter.circle_filled(p, 2.0, t.accent);
            } else if let Some((_, p)) = hit {
                painter.circle_stroke(*p, 7.0, Stroke::new(1.0, t.accent));
            }
            if self.tool == Tool::Place
                && !self.palette.is_open()
                && let Some((_, _, unit)) = self
                    .ghost
                    .as_ref()
                    .filter(|(c, _, _)| Some(*c) == self.component)
            {
                // The ghost outlines the shapes and pin stubs core resolves
                // for the unit, at the snapped pointer.
                let ghost = symbol_view::View {
                    origin: screen(world(pointer)),
                    scale,
                };
                let stroke = Stroke::new(1.5, t.accent);
                for shape in &unit.shapes {
                    symbol_view::paint_shape(&painter, ghost, &shape.shape, None, Some(stroke));
                }
                for pin in &unit.pins {
                    painter
                        .line_segment([ghost.screen(pin.end), ghost.screen(pin.body_end)], stroke);
                }
            }
            if self.tool == Tool::Wire
                && let Some(draft) = &self.wire
            {
                // The corners fixed so far, then the routed leg to where the
                // pointer would land: what `wire.draw` will store.
                let out_from = if draft.legs.is_empty() {
                    self.pin_outward(project, draft.from)
                } else {
                    None
                };
                let (end, out_to) = match landing
                    .and_then(|(target, _)| Some((target, target_position(project, target)?)))
                {
                    Some((target, pos)) => (pos, self.pin_outward(project, target)),
                    None => (world(pointer), None),
                };
                let avoid_pins = self.sheet_pin_positions(project);
                let path = path_edit::ScreenPath::new(
                    &wire_tool::rounded(
                        &draft.path_with_outward(
                            end,
                            out_from,
                            out_to,
                            self.wire_flipped,
                            &avoid_pins,
                        ),
                        self.new_radius(),
                    ),
                    scale,
                    &screen,
                );
                // Connection points it runs over join it: extra pins are ringed
                // in red; junctions and wire points are ringed in accent.
                let extra_pins = path_edit::ring_run_over_pins(
                    &painter,
                    &path.vertices,
                    pin_hits.iter().map(|(_, p)| *p),
                );
                path_edit::ring_run_over(
                    &painter,
                    &path.vertices,
                    junction_hits
                        .iter()
                        .map(|(_, p)| *p)
                        .chain(point_hits.iter().map(|(_, p)| *p)),
                );
                let stroke = Stroke::new(1.5, if extra_pins > 0 { t.error } else { t.accent });
                painter.add(egui::Shape::line(path.drawn, stroke));
            }
            if self.tool == Tool::Bus
                && let Some(from) = self.draw_from
            {
                let end = world(pointer);
                let width = (schematic::scene::BUS_MM as f32 * scale).max(3.0);
                // The elbow the second click stores (`bus_tool_click`).
                let elbow = [end[0], from[1]];
                painter.add(egui::Shape::line(
                    vec![screen(from), screen(elbow), screen(end)],
                    Stroke::new(width, t.accent),
                ));
            }
            if self.tool == Tool::BusEntry {
                let spine = world(pointer);
                let d = self.drafts.bus_entry_delta_mm;
                let entry_at = [spine[0] - d[0], spine[1] - d[1]];
                let width = (schematic::scene::BUS_ENTRY_MM as f32 * scale).max(1.5);
                painter.line_segment(
                    [screen(entry_at), screen(spine)],
                    Stroke::new(width, t.accent),
                );
            }
        }
        // Hovering a path highlights it, in the order a click picks: a pin
        // or symbol goes first.
        let resting = response.hover_pos().filter(|_| {
            self.tool == Tool::Select
                && self.path_drag.is_none()
                && self.drag.is_none()
                && self.item_drag.is_none()
                && self.group_drag.is_none()
                && self.blocks.drag.is_none()
                && self.box_from.is_none()
        });
        let body_under = resting.and_then(body_at);
        self.hovered_segment = resting
            .filter(|p| {
                body_under.is_none() && pin_hits.iter().all(|(_, q)| q.distance(*p) >= PIN_HIT_PX)
            })
            .and_then(|p| path_edit::hovered(&wire_paths, p));
        if let Some((wire, segment)) = self.hovered_segment
            && let Some((_, points)) = wire_paths.iter().find(|(id, _)| *id == wire)
        {
            path_edit::paint_hover(&painter, points, segment);
        }
        // Top-left block name pills and automatic external port markers over wires & symbols.
        self.paint_block_overlays(&painter, view, project);
        self.blocks.hovered = resting
            .filter(|p| {
                body_under.is_none()
                    && self.hovered_segment.is_none()
                    && pin_hits.iter().all(|(_, q)| q.distance(*p) >= PIN_HIT_PX)
            })
            .and_then(|p| self.pick_block_border(project, view, p));
        // What it is, in a card: the pin, symbol or wire a click picks; the
        // selected symbol while the canvas has the keyboard.
        let rests = !self.palette.is_open() && crate::about::Card::rests(ui.ctx());
        let pointer = resting.filter(|_| rests && response.hovered());
        let symbol = |id: Id, occurrence: Id, delta: Point| {
            let b = self.placed_bounds.get(&occurrence)?;
            let corner = |p: Point| screen([p[0] + delta[0], p[1] + delta[1]]);
            let over = Over::bounds([corner(b.min), corner(b.max)].into_iter().chain(pointer))?;
            Some(Target::new(About::Part(id), over))
        };
        let under = |p: Pos2| {
            let pin = pin_lines
                .iter()
                .map(|(e, end, line)| (e, end, line, segment_distance(p, *end, *line)))
                .filter(|(_, end, _, d)| end.distance(p) < PIN_HIT_PX || *d < WIRE_HIT_PX)
                .min_by(|a, b| a.3.total_cmp(&b.3));
            if let Some((endpoint, end, line, _)) = pin {
                // The part this use of the sheet stands for.
                let instance = self
                    .path
                    .as_ref()
                    .and_then(|path| project.sheet_use(path))
                    .and_then(|u| u.parts.get(&endpoint.instance))
                    .copied()
                    .unwrap_or(endpoint.instance);
                let over = Rect::from_two_pos(*end, *line).expand(PIN_HIT_PX);
                let pin = About::Pin(Endpoint {
                    instance,
                    ..*endpoint
                });
                return Some(Target::new(pin, Over::Rect(over)));
            }
            if let Some((id, occurrence)) = body_under {
                let delta = body_hits.iter().find(|b| b.1 == occurrence)?.3;
                return symbol(id, occurrence, delta);
            }
            let (wire, _) = self.hovered_segment?;
            let (_, path) = wire_paths.iter().find(|(id, _)| *id == wire)?;
            let net = self.wire_nets.get(&wire).copied();
            Some(Target::new(
                About::Wire { wire, net },
                Over::Path(path.drawn.clone()),
            ))
        };
        let target = match pointer {
            Some(p) => under(p),
            None if rests && self.tool == Tool::Select && response.has_focus() => {
                self.selected.and_then(|id| {
                    let (_, occurrence, _, delta) = body_hits.iter().find(|b| b.0 == id)?;
                    symbol(id, *occurrence, *delta)
                })
            }
            None => None,
        };
        if let Some(p) = pointer
            && let Some(Target {
                subject: About::Pin(endpoint),
                ..
            }) = &target
        {
            pin_badges::paint_pin_hover_badges(&painter, p, project, *endpoint, &t);
        }
        self.hover_card
            .show(ui, project, engine.revision(), target, pointer, clear);
        // What the path being dragged would land on and run over.
        if let Some(drag) = &self.path_drag {
            let path: Vec<Pos2> = drag.now.iter().map(|v| screen(v.at)).collect();
            path_edit::ring_run_over(
                &painter,
                &path,
                pin_hits
                    .iter()
                    .map(|(_, p)| *p)
                    .chain(junction_hits.iter().map(|(_, p)| *p))
                    .chain(point_hits.iter().map(|(_, p)| *p)),
            );
            if let Some((_, p)) = drag.landing {
                painter.circle_stroke(screen(p), SNAP_MARKER_PX, Stroke::new(1.5, t.accent));
                painter.circle_filled(screen(p), 2.0, t.accent);
            }
        }
        self.paint_path_handles(&painter, project, &wire_paths);
        if response.clicked()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let pin = pin_hits
                .iter()
                .filter(|(_, p)| p.distance(pointer) < PIN_HIT_PX)
                .min_by(|a, b| a.1.distance(pointer).total_cmp(&b.1.distance(pointer)))
                .map(|(e, _)| *e);
            match self.tool {
                // A click beside the open assign palette dismisses it.
                Tool::Select | Tool::Wire if self.palette.is_open() => self.palette.close(),
                // A click beside the open palette dismisses it.
                Tool::Place if self.palette.is_open() => {
                    self.palette.close();
                    self.tool = Tool::Select;
                }
                Tool::Place => {
                    if let Some((request, _)) = self
                        .component
                        .and_then(|c| choices_for(project, c, self.physical))
                        && let Some(position) = sheet_nm(world(pointer))
                    {
                        // The first placement finishes the create.
                        self.template_join =
                            self.template_armed.take().filter(|r| engine.still_at(*r));
                        output = Some(Operation::Instance(InstanceCommand::Place(NewInstance {
                            sheet: Some(self.sheet),
                            position: Some(position),
                            properties: sparksmith_core::catalog::generic::properties(
                                &project.library,
                                request.component,
                                &self.place_values,
                            ),
                            ..request
                        })));
                    }
                }
                Tool::Bus => {
                    output = self.bus_tool_click(project, world(pointer));
                }
                Tool::BusEntry => {
                    output = self.bus_entry_click(project, world(pointer));
                }
                Tool::Label(_) => {
                    let landing = target_at(pointer)
                        .and_then(|(target, _)| Some((target, target_position(project, target)?)));
                    output = self.tool_click(world(pointer), landing);
                    if let Some(op) = &output {
                        label_action(ui.ctx(), op);
                    }
                }
                Tool::SheetSymbol | Tool::Draw(_) => {
                    output = self.tool_click(world(pointer), None);
                }
                Tool::BlockArea => {}
                // A click on a junction point removes it; on a wire, or
                // where wires cross, it puts one there.
                Tool::Junction => {
                    if let Some((junction, _)) = junction_at(pointer) {
                        output = Some(Operation::Schematic(SchematicCommand::RemoveJunction {
                            junction,
                        }));
                    } else if let Some((WireTarget::OnWire(point), _)) = wire_point_at(pointer) {
                        output = Some(Operation::Schematic(SchematicCommand::PlaceJunction {
                            sheet: Some(self.sheet),
                            position: point.at,
                        }));
                    } else {
                        // A miss says why nothing happened.
                        kit::toast::post(
                            ui.ctx(),
                            kit::severity::Level::Info,
                            JUNCTION_MISS,
                            Vec::new(),
                        );
                    }
                }
                // The second click of a double-click ends the wire at the
                // point the first one fixed, with a free end.
                Tool::Wire if response.double_clicked() => {
                    output = self.end_wire_here(ui.ctx(), engine);
                }
                Tool::NoConnect => {
                    output = self.no_connect_click(ui.ctx(), project, pin, body_at(pointer));
                }
                Tool::Wire => {
                    let target = target_at(pointer)
                        .and_then(|(target, _)| Some((target, target_position(project, target)?)));
                    output = self.wire_click(ui.ctx(), engine, target, world(pointer));
                }
                Tool::Select if ui.input(|i| i.modifiers.shift) => {
                    let id = pin.map(|p| p.instance).or(body_at(pointer).map(|b| b.0));
                    let item = self.item_at(project, view.world(pointer), tolerance);
                    let object = id
                        .map(|id| ClipObject::Instance { id })
                        .or(hit_wire.map(|id| ClipObject::Wire { id }))
                        .or(item.and_then(group::item_object));
                    if let Some(object) = object {
                        self.toggle_object(object, project);
                    } else if item.is_some() {
                        kit::toast::post(
                            ui.ctx(),
                            kit::severity::Level::Info,
                            "Sheet symbols and pins cannot join a group selection yet",
                            Vec::new(),
                        );
                    }
                }
                Tool::Select => {
                    let body = body_at(pointer);
                    let id = pin.map(|p| p.instance).or(body.map(|b| b.0));
                    let item = self.item_at(project, view.world(pointer), tolerance);
                    let block_hit = self.pick_block_border(project, view, pointer);
                    // A square is on top of everything; a segment under a
                    // symbol is the symbol's.
                    let grab = self
                        .path_grab(project, &wire_paths, pointer)
                        .filter(|(_, g)| id.is_none() || !matches!(g, path_edit::Grab::Segment(_)));
                    if let Some(grab) = grab {
                        output = self.path_click(
                            ui.ctx(),
                            engine,
                            grab,
                            view.world(pointer),
                            response.double_clicked(),
                        );
                    } else if id.is_some() {
                        self.select(id, body.map(|b| b.1), project);
                    } else if hit_wire.is_none()
                        && let Some(item) = item
                    {
                        self.select_item(Some(item), project);
                    } else if hit_wire.is_none()
                        && let Some(block_id) = block_hit
                    {
                        self.select_block(block_id, project);
                    } else {
                        self.select(None, None, project);
                        self.selected_wire = hit_wire;
                    }
                }
            }
        }
        // A right-click opens the menu of what is under the pointer, in
        // the order a click picks: a pin, a symbol, a wire, a sheet item,
        // else the sheet. It selects that first unless it is selected.
        if response.secondary_clicked()
            && self.tool == Tool::Select
            && !self.palette.is_open()
            && !self.update.is_open()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let pin = pin_hits
                .iter()
                .filter(|(_, p)| p.distance(pointer) < PIN_HIT_PX)
                .min_by(|a, b| a.1.distance(pointer).total_cmp(&b.1.distance(pointer)))
                .map(|(e, _)| *e);
            let target = if let Some(pin) = pin {
                menu::Target::Pin(pin)
            } else if let Some((instance, occurrence)) = body_at(pointer) {
                menu::Target::Symbol {
                    instance,
                    occurrence,
                }
            } else if let Some((WireTarget::OnWire(on), _)) = wire_point_at(pointer) {
                menu::Target::Wire {
                    wire: on.wire,
                    at: on.at.to_mm_f64(),
                }
            } else if let Some(item) = self.item_at(project, view.world(pointer), tolerance) {
                menu::Target::Item(item)
            } else {
                menu::Target::Sheet { at: world(pointer) }
            };
            let target = self.group_target(target);
            self.menu_select(project, target);
            self.menu.open(pointer, target);
        }
        // A drag from the selected path's square or segment edits it.
        if self.tool == Tool::Select
            && response.drag_started_by(egui::PointerButton::Primary)
            && !ui.input(|i| i.modifiers.shift)
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
            && let Some((wire, grab)) = self.path_grab(project, &wire_paths, pointer)
            && (!matches!(grab, path_edit::Grab::Segment(_)) || body_at(pointer).is_none())
        {
            self.start_path_drag(project, wire, grab, view.world(pointer));
        }
        // A drag from a selected object moves the group; from empty canvas,
        // or with ⇧ from anywhere, it draws a selection rectangle.
        if self.tool == Tool::Select
            && !self.update.is_open()
            && !self.palette.is_open()
            && self.path_drag.is_none()
            && response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
        {
            let body = body_at(pointer);
            let item = self.item_at(project, view.world(pointer), tolerance);
            let block_hit = self.pick_block_border(project, view, pointer);
            let over_group = body.is_some_and(|(id, _)| self.group.instances.contains(&id))
                || matches!(wire_point_at(pointer), Some((WireTarget::OnWire(on), _))
                    if self.group.wires.contains(&on.wire))
                || item.is_some_and(|i| self.group.contains_item(i));
            if ui.input(|i| i.modifiers.shift) {
                self.box_from = Some(pointer);
            } else if over_group {
                self.start_group_drag(view.world(pointer));
            } else if body.is_none() && item.is_none() {
                if let Some(block_id) = block_hit {
                    self.select_block(block_id, project);
                    self.start_block_drag(project, block_id, view.world(pointer));
                } else {
                    self.box_from = Some(pointer);
                }
            }
        }
        if self.tool == Tool::Select
            && !self.update.is_open()
            && self.group_drag.is_none()
            && self.blocks.drag.is_none()
            && self.box_from.is_none()
            && self.path_drag.is_none()
            && response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
            && let Some((id, occurrence_id)) = body_at(pointer)
            && let Some(occurrence) = project.occurrence(occurrence_id)
        {
            let p = view.world(pointer);
            let o = occurrence.position.to_mm_f64();
            self.drag = Some((occurrence_id, [p[0] - o[0], p[1] - o[1]]));
            self.select(Some(id), Some(occurrence_id), project);
        }
        if self.tool == Tool::Select
            && !self.update.is_open()
            && self.drag.is_none()
            && self.group_drag.is_none()
            && self.blocks.drag.is_none()
            && self.box_from.is_none()
            && self.path_drag.is_none()
            && response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
            && body_at(pointer).is_none()
            && let Some(item) = self.item_at(project, view.world(pointer), tolerance)
            && let Some(at) = sheet_ui::anchor(project, item)
            && !matches!(item, Item::SheetPin(_))
        {
            let p = view.world(pointer);
            self.select_item(Some(item), project);
            self.item_drag = Some((item, [p[0] - at[0], p[1] - at[1]]));
        }
        if self.group_drag.is_some()
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            self.group_drag_to(project, view.world(pointer), grid);
        }
        if self.blocks.drag.is_some()
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            self.block_drag_to(project, view.world(pointer), grid);
        }
        // A corner lands on a connection point (a T), a free end on any
        // target; a segment follows the grid. None lands on its own wire.
        if let Some(drag) = &self.path_drag
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            let own = project.wire(drag.wire).map(|w| (w.id, w.from, w.to));
            let landing = match drag.grab {
                path_edit::Grab::Corner(_) => point_at(pointer),
                path_edit::Grab::End(_) => target_at(pointer),
                path_edit::Grab::Segment(_) | path_edit::Grab::Radius(_) => None,
            }
            .filter(|(target, _)| match *target {
                WireTarget::OnWire(on) => own.is_none_or(|o| o.0 != on.wire),
                WireTarget::Free(f) => {
                    own.is_none_or(|o| o.1 != WireEnd::Free(f) && o.2 != WireEnd::Free(f))
                }
                _ => true,
            })
            .and_then(|(target, _)| Some((target, target_position(project, target)?)));
            let free = ui.input(|i| i.modifiers.alt);
            self.path_drag_to(view.world(pointer), grid, landing, free);
        }
        let dragged_box = self
            .box_from
            .zip(ui.input(|i| i.pointer.latest_pos()))
            .map(|(from, to)| sparksmith_ui::selection::BoxSel::from_drag(from, to));
        if let Some(bx) = dragged_box.clone() {
            group::paint_box(&painter, bx);
        }
        if response.drag_stopped_by(egui::PointerButton::Primary) {
            if let Some(op) = self.finish_group_drag() {
                output = Some(op);
            }
            if let Some(op) = self.finish_block_drag(project) {
                output = Some(op);
            }
            if let Some(op) = self.finish_path_drag(ui.ctx(), engine) {
                output = Some(op);
            }
            if let Some(bx) = dragged_box {
                self.box_from = None;
                let picked = self.box_pick(project, view, m, bx, &wire_paths);
                self.finish_box(project, picked, ui.input(|i| i.modifiers.shift));
            }
        }
        if let Some((item, offset)) = self.item_drag
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            let p = view.world(pointer);
            self.item_preview = Some((item, snap([p[0] - offset[0], p[1] - offset[1]], grid)));
        }
        if response.drag_stopped_by(egui::PointerButton::Primary)
            && let Some((item, to)) = self.item_preview.take()
        {
            self.item_drag = None;
            if sheet_ui::anchor(project, item) != Some(to) {
                output = sheet_ui::moved(project, item, to);
            }
        }
        if self.tool == Tool::SheetSymbol
            && response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
        {
            self.rect_from = Some(world(pointer));
        }
        if self.tool == Tool::SheetSymbol
            && let Some(from) = self.rect_from
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            let b = Rect::from_two_pos(screen(from), screen(world(pointer)));
            painter.rect_stroke(b, 0.0, Stroke::new(1.5, t.accent), egui::StrokeKind::Middle);
            if response.drag_stopped_by(egui::PointerButton::Primary) {
                self.rect_from = None;
                output = self.sheet_symbol_rect(from, world(pointer));
            }
        }
        if self.tool == Tool::BlockArea
            && let Some(op) = self.block_tool_pointer(ui, &painter, &response, engine, view, grid)
        {
            output = Some(op);
        }
        // A line or rectangle is drawn by dragging too, from where the
        // press began to where it ends (Beta.2 QA BUG-S2-03).
        if matches!(self.tool, Tool::Draw(DrawTool::Line | DrawTool::Rect))
            && response.drag_started_by(egui::PointerButton::Primary)
            && self.draw_from.is_none()
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
        {
            self.draw_from = Some(world(pointer));
        }
        if matches!(self.tool, Tool::Draw(DrawTool::Line | DrawTool::Rect))
            && response.drag_stopped_by(egui::PointerButton::Primary)
            && self.draw_from.is_some()
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            output = self.tool_click(world(pointer), None);
        }
        // A line or rectangle being drawn follows the pointer.
        if let (Tool::Draw(kind), Some(from)) = (self.tool, self.draw_from)
            && let Some(pointer) = response.hover_pos()
        {
            let (a, b) = (screen(from), screen(world(pointer)));
            let stroke = Stroke::new(1.5, t.accent);
            if kind == DrawTool::Rect {
                painter.rect_stroke(
                    Rect::from_two_pos(a, b),
                    0.0,
                    stroke,
                    egui::StrokeKind::Middle,
                );
            } else {
                painter.line_segment([a, b], stroke);
            }
        }
        // Double-clicking a sheet symbol opens its sheet.
        if self.tool == Tool::Select
            && response.double_clicked()
            && let Some(pointer) = response.interact_pointer_pos()
            && let Some(Item::SheetSymbol(id)) =
                self.item_at(project, view.world(pointer), tolerance)
        {
            self.open_symbol(id, project);
        }
        if let Some((id, offset)) = self.drag
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            let p = view.world(pointer);
            self.preview = Some((id, snap([p[0] - offset[0], p[1] - offset[1]], grid)));
        }
        if response.drag_stopped_by(egui::PointerButton::Primary)
            && let Some((occurrence, position)) = self.preview.take()
        {
            self.drag = None;
            self.draft_position = position;
            output = sheet_nm(position).and_then(|position| {
                operation(SchematicCommand::MoveUnit {
                    occurrence,
                    position,
                })
            });
        }
        crate::review_pins_ui::paint_schematic_review_pins(ui, &painter, rect, |x_nm, y_nm| {
            view.screen([x_nm as f64 / 1_000_000.0, y_nm as f64 / 1_000_000.0])
        });
        let _ = crate::spot_tool::handle_schematic_canvas(
            ui,
            &painter,
            rect,
            project,
            self.sheet,
            |p| view.world(p),
            |w| view.screen(w),
        );
        crate::collab_ui::paint_active_workspace_presence(
            &painter,
            "schematic",
            |pos_nm| {
                Some(view.screen([
                    pos_nm[0] as f64 / 1_000_000.0,
                    pos_nm[1] as f64 / 1_000_000.0,
                ]))
            },
            |item_id| {
                let occ = project.occurrences.iter().find(|o| {
                    o.sheet == self.sheet
                        && project.instance(o.instance).is_some_and(|inst| {
                            inst.designator == item_id || format!("inst:{}", inst.id) == item_id
                        })
                })?;
                let unit = unit_of(project, occ)?;
                let b = symbol_bounds(unit, schematic::occurrence_transform(occ));
                let p0 = view.screen([f64::from(b.min.x), f64::from(b.min.y)]);
                let p1 = view.screen([f64::from(b.max.x), f64::from(b.max.y)]);
                Some(Rect::from_two_pos(p0, p1))
            },
        );
        if let Some(hint) = canvas_hint(self, project) {
            paint_canvas_hint(&painter, clear, &hint);
        }
        if let Some(op) = self.show_menu(ui.ctx(), engine) {
            output = Some(op);
        }
        output
    }

    /// Where the palette's Enter places `unit`: the free 5 mm grid point
    /// nearest the view centre whose symbol bounds (body and pin ends, plus
    /// a margin) clear every drawn symbol and lie inside the visible canvas
    /// `rect`: the part the Browser and properties cards leave clear.
    /// Falls back to the view centre when the view has no free spot.
    fn drop_point(&self, project: &Project, unit: &Unit, rect: Rect, grid: f64) -> Point {
        const MARGIN: f32 = 2.5;
        // Candidates step by the whole number of symbol-grid pitches nearest
        // the 5 mm sheet grid, so every drop point is on the symbol grid.
        let pitch = grid.max(f64::EPSILON);
        let step = pitch * (SHEET_GRID_MM / pitch).round().max(1.0);
        let snap = |v: f64| (v / pitch).round() * pitch;
        let scale = f64::from(self.scale);
        let centre = [
            snap(f64::from(-self.pan.x) / scale),
            snap(f64::from(self.pan.y) / scale),
        ];
        // The visible world, y up.
        let half = [
            f64::from(rect.width()) / scale / 2.0,
            f64::from(rect.height()) / scale / 2.0,
        ];
        let view_centre = [
            f64::from(-self.pan.x) / scale,
            f64::from(self.pan.y) / scale,
        ];
        let visible = Rect::from_min_max(
            pos2(
                (view_centre[0] - half[0]) as f32,
                (view_centre[1] - half[1]) as f32,
            ),
            pos2(
                (view_centre[0] + half[0]) as f32,
                (view_centre[1] + half[1]) as f32,
            ),
        );
        let taken: Vec<Rect> = self
            .placed
            .values()
            .filter_map(|p| p.bounds(TextMetric::default()).map(sheet_rect))
            .chain(
                // Occurrences placed this revision are not resolved yet.
                project
                    .occurrences
                    .iter()
                    .filter(|o| !self.placed.contains_key(&o.id))
                    .filter_map(|o| {
                        Some(symbol_bounds(
                            unit_of(project, o)?,
                            schematic::occurrence_transform(o),
                        ))
                    }),
            )
            .collect();
        let steps = |extent: f64| ((extent / step).ceil() as i32).clamp(0, 64);
        let (nx, ny) = (steps(half[0]), steps(half[1]));
        let mut candidates: Vec<(f64, i32, i32)> = (-ny..=ny)
            .flat_map(|j| (-nx..=nx).map(move |i| (i, j)))
            .map(|(i, j)| {
                let d = f64::from(i * i + j * j);
                (d, j, i)
            })
            .collect();
        // Nearest first; ties go down the sheet, then to the right.
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        candidates
            .into_iter()
            .map(|(_, j, i)| {
                [
                    centre[0] + f64::from(i) * step,
                    centre[1] + f64::from(j) * step,
                ]
            })
            .find(|p| {
                let bounds = symbol_bounds(unit, Transform2::translation(*p)).expand(MARGIN);
                visible.contains_rect(bounds) && taken.iter().all(|r| !r.intersects(bounds))
            })
            .unwrap_or(centre)
    }

    /// Where a wire end is drawn while a dragged occurrence moves its pin, a
    /// dragged label moves or a dragged sheet symbol moves its pin.
    /// Junctions and free ends stay where they are.
    fn preview_end(&self, project: &Project, end: WireEnd, original: Point) -> Point {
        if let Some(at) = self.group_drag.as_ref().and_then(|d| d.dot(end)) {
            return at;
        }
        if let Some(at) = self.block_drag_dot(end) {
            return at;
        }
        match (end, self.item_preview) {
            (WireEnd::Terminal(endpoint), _) => self.preview_endpoint(project, endpoint, original),
            (WireEnd::Label(l), Some((Item::Label(id), to))) if l.label == id => to,
            (WireEnd::SheetPin(p), Some((Item::SheetSymbol(id), to))) => project
                .sheet_pin(p.sheet_pin)
                .filter(|(symbol, _)| symbol.id == id)
                .map_or(original, |(symbol, _)| {
                    let at = symbol.position_mm();
                    [original[0] + to[0] - at[0], original[1] + to[1] - at[1]]
                }),
            _ => original,
        }
    }

    /// Where a wire end is drawn while its unit's occurrence is dragged.
    fn preview_endpoint(&self, project: &Project, endpoint: Endpoint, original: Point) -> Point {
        if let Some((id, position)) = self.preview
            && let Some(occurrence) = project.occurrence(id)
            && occurrence.instance == endpoint.instance
            && let Some(instance) = project.instance(endpoint.instance)
            && let Ok(resolved) = instances::resolve(&project.library, instance)
            && instances::owning_unit(&resolved.symbol.definition, endpoint.terminal)
                == Some(occurrence.unit)
        {
            let at = occurrence.position.to_mm_f64();
            return [
                original[0] + position[0] - at[0],
                original[1] + position[1] - at[1],
            ];
        }
        original
    }
}

/// Fields the pinned component shows on the symbol, with their effective
/// text as formatted in core.
fn shown_fields(
    project: &Project,
    instance: &sparksmith_core::ComponentInstance,
) -> Vec<FieldBuffer> {
    instances::effective_fields(&project.library, instance)
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.show_on_symbol)
        .map(|f| {
            let text = f.text.unwrap_or_default();
            FieldBuffer {
                field: f.field.id,
                revision: f.field,
                label: f.label,
                loaded: text.clone(),
                text,
            }
        })
        .collect()
}

/// Snap a sheet point to a grid of pitch `step` through the origin.
fn snap(p: Point, step: f64) -> Point {
    if !(step.is_finite() && step > 0.0) {
        return p;
    }
    p.map(|v| (v / step).round() * step)
}

/// A core box in sheet millimetres as an egui rectangle (y still up).
fn sheet_rect(b: Bounds) -> Rect {
    Rect::from_min_max(
        pos2(b.min[0] as f32, b.min[1] as f32),
        pos2(b.max[0] as f32, b.max[1] as f32),
    )
}

/// A unit's extent in sheet millimetres (y up) when placed through `t`,
/// from the core's unit bounds (graphics, approximate text and pin stubs),
/// or a point when it draws nothing.
fn symbol_bounds(unit: &Unit, t: Transform2) -> Rect {
    let at = t.translate;
    let local = unit
        .bounds(TextMetric::default())
        .unwrap_or(Bounds::point([0.0, 0.0]));
    let placed = Bounds::of(local.corners().map(|c| t.apply(c))).unwrap_or(Bounds::point(at));
    sheet_rect(placed)
}

fn segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let delta = b - a;
    let length = delta.length_sq();
    if length <= f32::EPSILON {
        return p.distance(a);
    }
    let t = ((p - a).dot(delta) / length).clamp(0.0, 1.0);
    p.distance(a + delta * t)
}

/// The one-line canvas hint for the current tool and selection, if any.
/// The card never repeats it.
fn canvas_hint(editor: &SchematicEditor, project: &Project) -> Option<String> {
    use crate::keys::COMMAND_KEY;
    if editor.update.is_open() || editor.palette.is_open() || editor.resolve.is_open() {
        return None;
    }
    Some(match editor.tool {
        Tool::Wire if editor.wire.is_some() => {
            "Click adds a corner · a pin or wire ends · double-click or Esc ends here".to_owned()
        }
        Tool::Wire => "Click a pin, wire or empty space to start".to_owned(),
        Tool::Bus if editor.draw_from.is_some() => {
            "Click the other end of the bus · Esc cancels".to_owned()
        }
        Tool::Bus => "Click to start a bus spine · Esc ends".to_owned(),
        Tool::BusEntry => format!(
            "Click a bus spine to tap {} · Esc ends",
            editor.drafts.bus_entry_member
        ),
        Tool::Junction => {
            "Click a wire or a crossing to join there · click a junction point to remove it · Esc ends"
                .to_owned()
        }
        Tool::NoConnect => no_connect::HINT.to_owned(),
        Tool::Place => match editor.component.and_then(|c| project.library.component(c)) {
            Some(component) => format!("Click to place {} · Esc ends", component.meta.name),
            None => "Publish a component to place it".to_owned(),
        },
        Tool::Label(_) => "Click a wire or pin to attach a label · Esc ends".to_owned(),
        Tool::SheetSymbol => "Click or drag a rectangle for a new sheet · Esc ends".to_owned(),
        Tool::BlockArea if editor.blocks.draft_points.is_empty() => {
            "Drag a rectangle or click corners to outline a block · Esc cancels".to_owned()
        }
        Tool::BlockArea if editor.blocks.draft_points.len() < 3 => {
            "Click at least 3 corners · Backspace undoes · Esc cancels".to_owned()
        }
        Tool::BlockArea => {
            "Click to add corner · click first corner, double-click, or Enter closes · Esc cancels"
                .to_owned()
        }
        Tool::Draw(DrawTool::Note) => "Click to add the note · Esc ends".to_owned(),
        Tool::Draw(_) if editor.draw_from.is_some() => {
            "Click the other end · Esc cancels".to_owned()
        }
        Tool::Draw(_) => "Click to start · Esc ends".to_owned(),
        Tool::Select if !editor.group.is_empty() => {
            format!("Drag to move · {COMMAND_KEY}+R rotates · Shift+X mirrors · Delete removes")
        }
        Tool::Select if editor.blocks.selected.is_some() => {
            "Drag dashed border to move block · Delete removes block (parts stay)".to_owned()
        }
        Tool::Select if editor.edited_path(project).is_some() => {
            "Drag reshapes · double-click adds or drops a corner · ⇧Delete splits".to_owned()
        }
        Tool::Select if editor.item.is_some() => "Drag to move · Delete removes".to_owned(),
        Tool::Select if editor.selected.is_some() => {
            format!("Drag to move · {COMMAND_KEY}+R rotates · Shift+X mirrors")
        }
        Tool::Select if project.instances.is_empty() => {
            "This project has no parts yet · P finds and places one".to_owned()
        }
        Tool::Select => "Click to select · drag to move · P places".to_owned(),
    })
}

/// Paint `text` as one dim line at the canvas's bottom-left corner, cut
/// short of the centred canvas buttons.
fn paint_canvas_hint(painter: &egui::Painter, rect: Rect, text: &str) {
    crate::kit::canvas_hint(painter, rect, Tokens::get().space_12, text);
}

impl crate::issues::Locate for SchematicEditor {
    /// Select what `refs` name on the sheet and bring it into view: the
    /// first instance (directly, or through a pad, unit, property, terminal
    /// or symbol occurrence), else the first net. The view frames every
    /// named symbol, terminal and net pin. Selection and view only; the
    /// document is never touched.
    fn locate(&mut self, engine: &Engine, refs: &[ObjectRef]) -> bool {
        self.refresh_connectivity(engine);
        let project = engine.project();
        // A label, sheet symbol, sheet pin or sheet: show its sheet and
        // select it there.
        for object in refs {
            // A wire: select its whole path and frame its free ends (or the
            // path when it has none).
            if let ObjectRef::Wire { id } = *object
                && let Some(wire) = project.wire(id)
                && let Some(path) = schematic::wire_path(project, wire)
            {
                let free: Vec<Point> = [wire.from, wire.to]
                    .into_iter()
                    .filter_map(WireEnd::free_point)
                    .collect();
                let points = if free.is_empty() { path } else { free };
                self.palette.close();
                self.resolve.close();
                self.switch_sheet(Some(wire.sheet), project);
                self.select(None, None, project);
                self.selected_wire = Some(id);
                self.tool = Tool::Select;
                self.frame_request = points
                    .into_iter()
                    .map(Bounds::point)
                    .reduce(Bounds::union)
                    .map(|b| b.inflated(15.0));
                self.refresh_scene(engine);
                return true;
            }
            let item = match *object {
                ObjectRef::Label { id } => Item::Label(id),
                ObjectRef::SheetSymbol { id } => Item::SheetSymbol(id),
                ObjectRef::SheetPin { id } => Item::SheetPin(id),
                ObjectRef::Sheet { sheet } if project.sheet(sheet).is_some() => {
                    self.palette.close();
                    self.resolve.close();
                    self.show_sheet(sheet, project);
                    self.tool = Tool::Select;
                    return true;
                }
                _ => continue,
            };
            let Some(at) = sheet_ui::anchor(project, item) else {
                continue;
            };
            self.palette.close();
            self.resolve.close();
            self.switch_sheet(sheet_ui::item_sheet(project, item), project);
            self.select_item(Some(item), project);
            self.tool = Tool::Select;
            self.frame_request = Some(Bounds::point(at).inflated(15.0));
            // The view moves to the sheet: rebuild what it draws.
            self.refresh_scene(engine);
            return true;
        }
        let mut first: Option<(Id, Option<Id>)> = None;
        let mut net = None;
        let mut occurrences: Vec<Id> = Vec::new();
        let mut points: Vec<Point> = Vec::new();
        for object in refs {
            let (instance, unit) = match *object {
                ObjectRef::Instance { id }
                | ObjectRef::Pad { instance: id, .. }
                | ObjectRef::Property { instance: id, .. } => (Some(id), None),
                ObjectRef::Unit { instance, unit } => (Some(instance), Some(unit)),
                ObjectRef::Terminal { endpoint } => {
                    points.extend(schematic::pin_position(project, endpoint));
                    (Some(endpoint.instance), None)
                }
                ObjectRef::Occurrence { id } => {
                    if let Some(o) = project.occurrence(id) {
                        first = first.or(Some((o.instance, Some(o.id))));
                        occurrences.push(o.id);
                    }
                    (None, None)
                }
                ObjectRef::Net { id } => {
                    net = net.or(project.net(id).map(|n| n.id));
                    (None, None)
                }
                _ => (None, None),
            };
            if let Some(id) = instance.filter(|id| project.instance(*id).is_some()) {
                let local = project.sheet_binding(id).map_or(id, |(_, local)| local);
                let of: Vec<Id> = project
                    .occurrences_of(local)
                    .filter(|o| unit.is_none_or(|u| o.unit == u))
                    .map(|o| o.id)
                    .collect();
                first = first.or(Some((id, of.first().copied())));
                occurrences.extend(of);
            }
        }
        if let Some(n) = net.and_then(|id| project.net(id)) {
            points.extend(
                n.terminals
                    .iter()
                    .filter_map(|e| schematic::pin_position(project, *e)),
            );
        }
        if first.is_none() && net.is_none() {
            return false;
        }
        let bounds = occurrences
            .iter()
            .filter_map(|o| self.placed_bounds.get(o).copied())
            .chain(points.into_iter().map(Bounds::point))
            .reduce(Bounds::union);
        self.palette.close();
        self.resolve.close();
        self.wire = None;
        match (first, net) {
            (Some((id, occurrence)), _) => {
                let sheet = occurrence
                    .and_then(|o| project.occurrence(o))
                    .map(|o| o.sheet);
                self.switch_sheet(sheet, project);
                self.set_path(project.sheet_binding(id).map(|(u, _)| u.path.clone()));
                self.select(Some(id), occurrence, project);
                self.tool = Tool::Select;
            }
            (None, Some(net)) => self.select_net(net, project),
            (None, None) => {}
        }
        self.frame_request = bounds;
        true
    }
}

impl SchematicEditor {
    /// Bring a located object's sheet `bounds` into view: centred, and
    /// zoomed out only as far as it needs to fit.
    fn frame_bounds(&mut self, bounds: Bounds, rect: Rect) {
        const MARGIN_MM: f64 = 5.0;
        let b = bounds.inflated(MARGIN_MM);
        let width = (b.max[0] - b.min[0]).max(f64::EPSILON) as f32;
        let height = (b.max[1] - b.min[1]).max(f64::EPSILON) as f32;
        let fit = (rect.width() / width).min(rect.height() / height);
        if fit < self.scale {
            self.scale = fit.clamp(SCALE_MIN, SCALE_MAX);
        }
        let [x, y] = b.center();
        // Sheet y is up, screen y down.
        self.pan = -Vec2::new(x as f32, -(y as f32)) * self.scale;
    }

    /// The Bus tool's card: vector or harness specification.
    fn bus_tool_section(&mut self, ui: &mut egui::Ui, project: &Project) {
        kit::section(ui, "bus-tool", "Bus", true, None, |ui| {
            let response = kit::text_row(ui, "Bus", &mut self.drafts.bus_spec);
            if self.drafts.bus_kind(project).is_none() {
                kit::field_error(
                    ui,
                    &response,
                    "Use vector syntax (DATA[0..7]) or a harness name (SPI1).",
                    true,
                );
            }
            kit::hint(
                ui,
                "Vector or harness spine",
                "Click two points to draw a bus spine. Supports DATA[0..7], DATA[7..0], or a named harness.",
            );
        });
    }

    /// The Bus entry tool's card: next member tap with automatic stepping.
    fn bus_entry_tool_section(&mut self, ui: &mut egui::Ui, project: &Project) {
        kit::section(ui, "bus-entry-tool", "Bus entry", true, None, |ui| {
            let _ = kit::text_row(ui, "Next member", &mut self.drafts.bus_entry_member);
            if let Some(bus) = self
                .drafts
                .bus_entry_bus
                .and_then(|id| project.bus(id))
                .filter(|b| b.sheet == self.sheet)
            {
                let name = bus
                    .label
                    .as_deref()
                    .map_or_else(|| bus.kind.display_name(), str::to_owned);
                kit::value_row(ui, "Bus", &name);
            }
            kit::hint(
                ui,
                "45-degree tap with auto-increment",
                "Placing DATA[0] primes DATA[1] next; on a harness it steps through each defined member.",
            );
        });
    }

    /// The Wire tool's card: where the wire starts, and one hint line.
    fn wiring_section(&mut self, ui: &mut egui::Ui, project: &Project) {
        if self.tool == Tool::Junction {
            kit::section(ui, "junction-tool", "Junction point", true, None, |ui| {
                kit::hint(
                    ui,
                    "Joins every wire at the point",
                    "A dot marks it. On a crossing it joins both wires; a wire may then end on it.",
                );
            });
            return;
        }
        kit::section(ui, "wiring", "Wire", true, None, |ui| {
            let start = self.wire.as_ref().map_or_else(
                || "Not started".to_owned(),
                |d| target_label(project, d.from),
            );
            kit::value_row(ui, "Start", &start);
            let elbow = if self.wire_flipped {
                "Vertical first (F)"
            } else {
                "Horizontal first (F)"
            };
            kit::value_row(ui, "Elbow", elbow);
            let arc = crate::keys::labelled(ui.ctx(), "Arc", "wire.arc");
            kit::check_row(ui, &arc, &mut self.wire_arc);
            kit::number_row(
                ui,
                "Radius",
                &mut self.wire_radius,
                "mm",
                0.1..=schematic::MAX_CORNER_RADIUS_MM,
            );
            kit::hint(
                ui,
                "Crossing wires are not joined",
                "A wire joins where its end lands on a pin or another wire; a dot marks the junction.",
            );
        });
    }
}

/// What a live card field did this frame (docs/sidebar-ia.md, principle
/// 13): nothing, a commit of its text, or Esc back to the stored value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Live {
    Idle,
    Commit,
    Revert,
}

/// One live text field after its row: Enter or focus loss commits text
/// that `changed`, Esc reverts it, and `invalid` text is marked under the
/// field and never commits. A refusal handed back for the field (its
/// operation was marked with [`Origin::Field`]) shows under it until the
/// field is edited again.
fn live(
    ui: &mut egui::Ui,
    response: &egui::Response,
    refused: &mut Option<(egui::Id, String)>,
    changed: bool,
    invalid: Option<&str>,
) -> Live {
    if let Some(message) = refusal::claim(ui.ctx(), Origin::Field(response.id)) {
        *refused = Some((response.id, message));
    }
    let own = |r: &Option<(egui::Id, String)>| r.as_ref().is_some_and(|(id, _)| *id == response.id);
    let state = if left_focus(ui, response) {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            Live::Revert
        } else if changed && invalid.is_none() {
            Live::Commit
        } else {
            Live::Idle
        }
    } else {
        Live::Idle
    };
    if (response.changed() || state != Live::Idle) && own(refused) {
        *refused = None;
    }
    if let Some(message) = invalid.filter(|_| state != Live::Revert) {
        kit::field_error(ui, response, message, true);
    } else if let Some((_, message)) = refused.as_ref().filter(|_| own(refused)) {
        kit::field_error(ui, response, message, true);
    }
    state
}

/// Whether the field gave up keyboard focus this frame. egui reports a
/// focus surrendered by Enter or Esc on that frame and again on the next,
/// so the repeat is ignored: one edit commits once.
fn left_focus(ui: &egui::Ui, response: &egui::Response) -> bool {
    let key = response.id.with("live-left");
    let frame = ui.ctx().cumulative_frame_nr();
    let last = ui.data(|d| d.get_temp::<u64>(key));
    if !response.lost_focus() {
        return false;
    }
    ui.data_mut(|d| d.insert_temp(key, frame));
    last.is_none_or(|last| last.saturating_add(1) != frame)
}

/// Whether keyboard focus left the controls inside `rect` this frame, and
/// whether it left by Esc: `Some(true)` reverts, `Some(false)` commits.
/// Moving between controls of the row keeps it, so a pair commits together.
fn focus_left(ui: &egui::Ui, key: egui::Id, rect: Rect) -> Option<bool> {
    let ctx = ui.ctx();
    let inside = ctx
        .memory(|m| m.focused())
        .and_then(|id| ctx.read_response(id))
        .is_some_and(|r| rect.contains(r.rect.center()));
    let was = ui.data(|d| d.get_temp::<bool>(key)).unwrap_or(false);
    ui.data_mut(|d| d.insert_temp(key, inside));
    (was && !inside).then(|| ui.input(|i| i.key_pressed(egui::Key::Escape)))
}

/// On-screen bounds of the pin marks in pixels: visible zoomed out, never
/// larger than the pin text zoomed in (the size comes from core's
/// [`schematic::PIN_RING_MM`] and [`schematic::NO_CONNECT_MM`]).
const PIN_MARK_PX: (f32, f32) = (2.0, 12.0);
/// The pin-mark stroke in sheet millimetres (thinner than the pin line).
const PIN_MARK_STROKE_MM: f32 = 0.15;

fn extra_pins_note(over: &[String]) -> String {
    let named = over.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let more = over.len().saturating_sub(3);
    if more == 0 {
        format!(
            "This wire runs over and joins extra pin(s): {named}. Confirm to connect them, or Cancel to reroute."
        )
    } else {
        format!(
            "This wire runs over and joins extra pin(s): {named} and {more} more. Confirm to connect them, or Cancel to reroute."
        )
    }
}

/// A drawn wire's toast, naming the pins it joins by running over them:
/// "Drew the wire, which also joins R1 pin 2".
fn joined_line(line: String, over: &[String]) -> String {
    if over.is_empty() {
        return line;
    }
    let named = over.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let more = over.len().saturating_sub(3);
    if more == 0 {
        format!("{line}, which also joins {named}")
    } else {
        format!("{line}, which also joins {named} and {more} more")
    }
}

/// The to-do ring's on-screen radius and stroke width at `scale`.
fn pin_ring(scale: f32) -> (f32, f32) {
    let radius = (schematic::PIN_RING_MM as f32 * scale).clamp(PIN_MARK_PX.0, PIN_MARK_PX.1);
    (radius, (PIN_MARK_STROKE_MM * scale).clamp(1.0, 2.0))
}

/// Where the to-do ring of `pin` is centred on screen: just outside the
/// connection end, so the pin line stops at the ring's edge.
fn pin_ring_centre(view: symbol_view::View, pin: &schematic::PlacedPin) -> Pos2 {
    let (radius, width) = pin_ring(view.scale);
    let o = pin.outward();
    view.screen(pin.end) + egui::vec2(o[0] as f32, -(o[1] as f32)) * (radius + 0.5 * width)
}

/// Paint a pin end's mark: nothing for a wired end, the Issues to-do ring
/// for one still needing a decision, a cross for a decided no-connect.
fn paint_pin_mark(
    painter: &egui::Painter,
    view: symbol_view::View,
    pin: &schematic::PlacedPin,
    mark: PinMark,
    dim: impl Fn(egui::Color32) -> egui::Color32,
) {
    let t = Tokens::get();
    let p = view.screen(pin.end);
    match mark {
        PinMark::Wired => {}
        PinMark::ToDo => {
            let ink = dim(kit::severity::ink(kit::severity::Level::ToDo));
            let (radius, width) = pin_ring(view.scale);
            painter.circle_stroke(pin_ring_centre(view, pin), radius, Stroke::new(width, ink));
        }
        PinMark::NoConnect => {
            let ink = dim(t.text_dim);
            let h =
                (schematic::NO_CONNECT_MM as f32 * view.scale).clamp(PIN_MARK_PX.0, PIN_MARK_PX.1);
            let stroke = Stroke::new((PIN_MARK_STROKE_MM * view.scale).clamp(1.0, 2.0), ink);
            painter.line_segment([p + egui::vec2(-h, -h), p + egui::vec2(h, h)], stroke);
            painter.line_segment([p + egui::vec2(-h, h), p + egui::vec2(h, -h)], stroke);
        }
    }
}

/// A sheet point in mm as the document and its commands hold it, in whole
/// nanometres; `None` off the sheet's ±2 m range, which no command takes.
pub(crate) fn sheet_nm(p: Point) -> Option<PointNm> {
    PointNm::from_mm_f64_rounded(p).ok()
}

/// Name a placing label tool's command for its refusal: "Can't place a
/// power port" for a power port (Beta.2 QA BUG-S2-01).
fn label_action(ctx: &egui::Context, operation: &Operation) {
    if let Operation::Schematic(SchematicCommand::PlaceLabel { kind, .. }) = operation {
        refusal::name_action(
            ctx,
            match kind {
                sparksmith_core::LabelKind::Power { .. } => "place a power port",
                _ => "place a label",
            },
        );
    }
}

/// A sheet point a test writes in mm; test points lie within the range.
#[cfg(test)]
pub(crate) fn pt(p: Point) -> PointNm {
    PointNm::from_mm_f64_rounded(p).unwrap_or_default()
}

/// A length a test writes in mm.
#[cfg(test)]
pub(crate) fn nm(mm: f64) -> sparksmith_core::units::Nm {
    sparksmith_core::units::Nm::from_mm_f64_rounded(mm).unwrap_or_default()
}

/// A turn a test writes in degrees.
#[cfg(test)]
pub(crate) fn mdeg(degrees: f64) -> sparksmith_core::units::Angle {
    sparksmith_core::units::Angle::from_degrees_f64_rounded(degrees).unwrap_or_default()
}

/// A shape a test writes in mm, as a library stores it; test shapes lie
/// within the range.
#[cfg(test)]
pub(crate) fn shape_nm(
    shape: sparksmith_core::geometry::Shape,
) -> sparksmith_core::library::ShapeNm {
    sparksmith_core::library::ShapeNm::from_mm_rounded(&shape).unwrap_or(
        sparksmith_core::library::ShapeNm::Line {
            a: PointNm::default(),
            b: PointNm::default(),
        },
    )
}

/// Where a Wire tool target sits on the sheet.
fn target_position(project: &Project, target: WireTarget) -> Option<Point> {
    match target {
        WireTarget::Terminal(e) => schematic::pin_position(project, e),
        WireTarget::Junction(j) => project.junction(j.junction).map(|j| j.position.to_mm_f64()),
        WireTarget::Label(l) => schematic::end_position(project, WireEnd::Label(l)),
        WireTarget::SheetPin(p) => schematic::end_position(project, WireEnd::SheetPin(p)),
        WireTarget::OnWire(p) => Some(p.at.to_mm_f64()),
        WireTarget::Free(f) => Some(f.point()),
    }
}

/// A wire end as people name it: a terminal label or "Junction".
fn end_label(project: &Project, end: WireEnd) -> String {
    match end {
        WireEnd::Terminal(e) => endpoint_label(project, e),
        WireEnd::Junction(_) => "Junction".to_owned(),
        WireEnd::Label(l) => project
            .label(l.label)
            .map_or_else(|| "Label".to_owned(), |l| l.name.clone()),
        WireEnd::SheetPin(p) => project
            .sheet_pin(p.sheet_pin)
            .map_or_else(|| "Sheet pin".to_owned(), |(_, p)| p.name.clone()),
        WireEnd::Free(_) => "Free end".to_owned(),
    }
}

/// A Wire tool target as people name it.
fn target_label(project: &Project, target: WireTarget) -> String {
    match target {
        WireTarget::Terminal(e) => endpoint_label(project, e),
        WireTarget::Junction(_) => "Junction".to_owned(),
        WireTarget::Label(l) => end_label(project, WireEnd::Label(l)),
        WireTarget::SheetPin(p) => end_label(project, WireEnd::SheetPin(p)),
        WireTarget::OnWire(p) => {
            let net = project
                .wire(p.wire)
                .and_then(|w| schematic::wire_net(project, w));
            net.map_or_else(|| "Wire".to_owned(), |n| format!("Wire on {}", n.name))
        }
        WireTarget::Free(f) => end_label(project, WireEnd::Free(f)),
    }
}

/// A terminal as people name it: the instance's designator and the
/// terminal's name ("R1 pin 2", "U3 pin VOUT").
fn endpoint_label(project: &Project, endpoint: Endpoint) -> String {
    let Some(instance) = project.instance(endpoint.instance) else {
        return format!("pin {}", endpoint.terminal);
    };
    let name = instances::resolve(&project.library, instance)
        .ok()
        .and_then(|r| {
            r.component
                .definition
                .terminal(endpoint.terminal)
                .map(|t| t.name.clone())
        })
        .unwrap_or_else(|| endpoint.terminal.to_string());
    format!("{} pin {name}", instance.designator)
}

#[cfg(test)]
mod bus_tests;
#[cfg(test)]
mod canvas_pictures;
#[cfg(test)]
mod generator_tests;
#[cfg(test)]
mod junction_tests;
#[cfg(test)]
mod part_tests;
#[cfg(test)]
mod path_edit_tests;
#[cfg(test)]
mod sheet_tests;
#[cfg(test)]
mod wire_end_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::kit;
    use egui::vec2;
    use sparksmith_core::fields::PropertyInput;
    use sparksmith_core::functions::{FunctionEdit, TerminalFunctions};
    use sparksmith_core::updates::InstanceChange;
    use sparksmith_ui::fonts;

    #[test]
    fn placed_instance_removal_opens_review_without_mutating_the_board()
    -> sparksmith_core::Result<()> {
        let engine = Engine::demo()?;
        let before = engine.project().clone();
        let r1 = engine.project().instances[0].id;
        let occurrence = engine.project().occurrences[0].id;
        let mut editor = SchematicEditor {
            wire: Some(WireDraft {
                from: WireTarget::Terminal(Endpoint {
                    instance: r1,
                    terminal: sparksmith_core::TerminalId(2),
                }),
                start: [0.0, 0.0],
                legs: Vec::new(),
            }),
            drag: Some((occurrence, [0.0, 0.0])),
            preview: Some((occurrence, [10.0, 10.0])),
            ..Default::default()
        };
        assert!(
            editor
                .stage_update(
                    &engine,
                    Change::Instance {
                        edit: InstanceChange::Remove { instance: r1 }
                    }
                )
                .is_none()
        );
        assert!(editor.update.is_open());
        assert!(editor.wire.is_none());
        assert!(editor.drag.is_none());
        assert!(editor.preview.is_none());
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    fn frame(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<Operation>) {
        let mut command = None;
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(700.0, 1400.0))),
                events,
                ..Default::default()
            },
            |ui| command = kit::form(ui, |ui| editor.inspector(ui, engine)),
        );
        (output, command)
    }

    /// Shown field values the instance's drawn symbol carries (the demo
    /// symbol draws no Field text), as core resolved them for the canvas.
    /// The values a symbol shows: its texts but the designator, and any
    /// stacked fields.
    fn symbol_values(editor: &SchematicEditor, engine: &Engine, instance: Id) -> Vec<String> {
        let designator = engine
            .project()
            .instance(instance)
            .map(|i| i.designator.clone())
            .unwrap_or_default();
        engine
            .project()
            .occurrences_of(instance)
            .filter_map(|o| editor.placed.get(&o.id))
            .flat_map(|p| p.texts.iter().chain(&p.fields).map(|t| t.text.clone()))
            .filter(|t| *t != designator)
            .collect()
    }

    fn texts(shape: &egui::Shape, out: &mut Vec<(String, Pos2)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                text.galley.job.text.clone(),
                text.pos + text.galley.size() * 0.5,
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }

    pub(super) fn shown(output: &egui::FullOutput) -> Vec<(String, Pos2)> {
        let mut out = Vec::new();
        for shape in &output.shapes {
            texts(&shape.shape, &mut out);
        }
        out
    }

    /// Click a button and return the operation the inspector emits.
    fn click(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        label: &str,
    ) -> Result<Option<Operation>, Box<dyn std::error::Error>> {
        let (output, _) = frame(editor, engine, ctx, vec![]);
        let point = shown(&output)
            .into_iter()
            .find(|(text, _)| text == label)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                let all: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
                format!("missing button {label} in {all:?}")
            })?;
        let press = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            editor,
            engine,
            ctx,
            vec![egui::Event::PointerMoved(point), press(true)],
        );
        Ok(frame(editor, engine, ctx, vec![press(false)]).1)
    }

    /// The demo plus an unwired R3, whose two terminals are single-terminal
    /// nets.
    fn with_unwired() -> Result<(Engine, Id), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let first = engine.project().instances[0].clone();
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R3".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(pt([30.0, 0.0])),
                    physical: first.physical,
                },
            )),
        )?;
        let r3 = engine
            .project()
            .instance_by_designator("R3")
            .map(|i| i.id)
            .ok_or("R3 missing")?;
        Ok((engine, r3))
    }

    /// B-e: the Sheet card's connected nets leave out single-terminal
    /// nets, and sits in the Design section, not under "On this sheet",
    /// because it counts the whole design (run 3, finding 20).
    #[test]
    fn the_sheet_counts_only_nets_joining_two_or_more_terminals()
    -> Result<(), Box<dyn std::error::Error>> {
        let (engine, _) = with_unwired()?;
        let nets = &engine.project().nets;
        let connected = nets.iter().filter(|n| n.terminals.len() >= 2).count();
        assert!(nets.len() > connected, "fixture has no single-terminal net");
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let shown = shown(&output);
        let at = |text: &str| {
            shown
                .iter()
                .find(|(t, _)| t == text)
                .map(|(_, p)| *p)
                .ok_or(format!("no {text}"))
        };
        // "Nets", its value "N connected": the row fits the Properties
        // column (night round 4 Q5), and it still says which nets count.
        let label = at("Nets")?;
        assert!(
            !shown.iter().any(|(t, _)| t == "Connected nets"),
            "one name only"
        );
        // The value is the text on the row's line.
        let value = shown
            .iter()
            .find(|(t, p)| t != "Nets" && (p.y - label.y).abs() < 2.0 && p.x > label.x)
            .ok_or("no Nets value")?;
        assert_eq!(value.0, format!("{connected} connected"));
        let (sheet, design, pages) = (at("ON THIS SHEET")?, at("DESIGN")?, at("PAGES")?);
        assert!(
            sheet.y < pages.y && pages.y < design.y && design.y < label.y,
            "the row is in the Design section, after the sheet's own"
        );
        Ok(())
    }

    /// In the Properties column's width the Sheet card cuts none of its
    /// texts: no "Removes what is drawn…" or "Connected…" (night round 4
    /// Q5). The Delete sheet hint is on the button's hover.
    #[test]
    fn the_sheet_card_fits_the_properties_column() -> Result<(), Box<dyn std::error::Error>> {
        let (mut engine, _) = with_unwired()?;
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::AddSheet {
                name: None,
                paper: None,
                orientation: None,
            }),
        )?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let output = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(230.0, 1400.0))),
                ..Default::default()
            },
            |ui| {
                kit::form(ui, |ui| editor.inspector(ui, &engine));
            },
        );
        let shown = shown(&output);
        assert!(shown.iter().any(|(t, _)| t == "Delete sheet"), "{shown:?}");
        fn elided(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) if text.galley.elided => {
                    out.push(text.galley.job.text.clone());
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| elided(s, out)),
                _ => {}
            }
        }
        let mut cut = Vec::new();
        for shape in &output.shapes {
            elided(&shape.shape, &mut cut);
        }
        assert!(cut.is_empty(), "cut: {cut:?}");
        Ok(())
    }

    /// A selected sheet symbol is in the Issues Selection scope with its
    /// pins, and its card has an issue row counting the unmatched pin's
    /// finding; a selected drawing names nothing (night round 4 Q3).
    #[test]
    fn a_selected_sheet_symbol_reports_its_issues() -> Result<(), Box<dyn std::error::Error>> {
        let (mut engine, _) = with_unwired()?;
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
                sheet: None,
                child: None,
                name: Some("Power".into()),
                position: pt([150.0, -40.0]),
                size: pt([30.0, 20.0]),
            }),
        )?;
        let symbol = engine
            .project()
            .sheet_symbols
            .last()
            .map(|s| s.id)
            .ok_or("no sheet symbol")?;
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::AddSheetPin {
                symbol,
                name: "PIN1".into(),
                shape: Default::default(),
                side: sparksmith_core::SheetSide::Left,
                offset: sparksmith_core::units::Nm::from_mm_f64_rounded(5.0)?,
            }),
        )?;
        let pin = engine
            .project()
            .sheet_symbol(symbol)
            .and_then(|s| s.pins.first())
            .map(|p| p.id)
            .ok_or("no pin")?;
        let mut editor = SchematicEditor::default();
        editor.select_item(Some(Item::SheetSymbol(symbol)), engine.project());
        let refs = editor.selected_item_refs(engine.project());
        assert_eq!(
            refs,
            [
                ObjectRef::SheetSymbol { id: symbol },
                ObjectRef::SheetPin { id: pin }
            ]
        );
        let card = editor.inspector_card(&engine);
        let slot = card.issues.ok_or("a sheet symbol has an issue row")?;
        assert_eq!(slot.label, "on Power");
        assert!(!slot.is_empty(), "the unmatched pin's finding: {slot:?}");
        Ok(())
    }

    /// The Sheet tool's "New sheet" field shows the name an empty field
    /// gives: the next free "Sheet n" after the sheets there are (night
    /// round 4 Q6).
    #[test]
    fn the_new_sheet_field_shows_the_name_it_will_get() -> Result<(), Box<dyn std::error::Error>> {
        let (engine, _) = with_unwired()?;
        let count = engine.project().sheets.list.len();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor {
            tool: Tool::SheetSymbol,
            ..Default::default()
        };
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let next = format!("Sheet {}", count + 1);
        let shown = shown(&output);
        assert!(
            shown.iter().any(|(t, _)| *t == next),
            "no placeholder {next}: {shown:?}"
        );
        Ok(())
    }

    fn press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// Click the field showing `shown` and replace its text with `text`
    /// (nothing is sent while typing); returns the frame's output.
    fn type_into(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        shown: &str,
        text: &str,
    ) -> Result<(egui::FullOutput, Option<Operation>), Box<dyn std::error::Error>> {
        assert!(click(editor, engine, ctx, shown)?.is_none());
        let mut events = vec![press(egui::Key::A, egui::Modifiers::COMMAND)];
        if text.is_empty() {
            events.push(press(egui::Key::Backspace, egui::Modifiers::NONE));
        } else {
            events.push(egui::Event::Text(text.into()));
        }
        Ok(frame(editor, engine, ctx, events))
    }

    /// Principle 13: a property commits live on Enter as one
    /// `instance.set_properties` edit; text the core parser rejects is
    /// marked under its field and never sent; Esc reverts; an empty box
    /// returns the field to its default. There is no Apply.
    #[test]
    fn typed_fields_commit_live_through_set_properties_with_core_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let r1 = engine.project().instances[0].id;
        let mut editor = SchematicEditor::default();
        editor.select(Some(r1), None, engine.project());
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        assert!(labels.iter().any(|t| t == "Resistance"), "{labels:?}");
        assert!(labels.iter().any(|t| t == "10 kΩ"), "{labels:?}");
        for gone in ["Apply", "Revert", "CHECKS"] {
            assert!(!labels.iter().any(|t| t == gone), "{gone} in {labels:?}");
        }
        assert_eq!(symbol_values(&editor, &engine, r1), vec!["10 kΩ"]);

        // Text of another kind is marked under the field with the core
        // diagnostic; neither typing nor Enter sends it.
        let (output, sent) = type_into(&mut editor, &engine, &ctx, "10 kΩ", "10 µF")?;
        assert!(sent.is_none());
        assert!(
            shown(&output)
                .iter()
                .any(|(t, _)| t.contains("µF") && t.contains("not a unit")),
            "no inline diagnostic"
        );
        let revision = engine.revision();
        let (output, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(sent.is_none(), "invalid text never commits: {sent:?}");
        assert_eq!(engine.revision(), revision);
        assert!(
            shown(&output).iter().any(|(t, _)| t.contains("not a unit")),
            "still marked after Enter"
        );
        // Esc puts the stored value back.
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(sent.is_none());
        let (_, sent) = type_into(&mut editor, &engine, &ctx, "10 µF", "1k")?;
        assert!(sent.is_none());
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(sent.is_none(), "Esc sends nothing");
        assert_eq!(editor.draft_fields[0].text, "10 kΩ");

        type_into(&mut editor, &engine, &ctx, "10 kΩ", "4k7")?;
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let operation = sent.ok_or("Enter sent nothing")?;
        let Operation::Instance(InstanceCommand::SetProperties { instance, edits }) = &operation
        else {
            return Err("properties bypassed instance.set_properties".into());
        };
        assert_eq!(*instance, r1);
        assert_eq!(
            edits,
            &[sparksmith_core::fields::PropertyEdit {
                field: editor.draft_fields[0].field,
                input: PropertyInput::Text("4k7".into()),
            }],
            "one field, parsed in core"
        );
        let before = engine.project().clone();
        engine.apply(engine.revision(), operation)?;
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(shown(&output).iter().any(|(t, _)| t == "4.7 kΩ"));
        assert_eq!(symbol_values(&editor, &engine, r1), vec!["4.7 kΩ"]);
        assert_eq!(editor.draft_fields[0].text, "4.7 kΩ");
        engine.undo()?;
        assert_eq!(engine.project(), &before, "one commit is one undo step");
        engine.redo()?;
        frame(&mut editor, &engine, &ctx, vec![]);
        // Clearing the box returns the field to its default.
        type_into(&mut editor, &engine, &ctx, "4.7 kΩ", "")?;
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        engine.apply(engine.revision(), sent.ok_or("clearing sent nothing")?)?;
        assert!(
            engine
                .project()
                .instance(r1)
                .is_some_and(|i| i.properties.is_empty())
        );
        Ok(())
    }

    /// The designator commits on Enter; a refusal (a designator in use)
    /// comes back to the field and shows under it, the typed text is kept
    /// and the document is unchanged; editing the field clears it.
    #[test]
    fn a_refused_designator_shows_under_its_field() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let r1 = engine.project().instances[0].id;
        let mut editor = SchematicEditor::default();
        editor.select(Some(r1), None, engine.project());
        type_into(&mut editor, &engine, &ctx, "R1", "R2")?;
        // As the app does: the operation and the origin marked with it.
        let (mut sent, mut origin) = (None, None);
        crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(700.0, 1400.0))),
                events: vec![press(egui::Key::Enter, egui::Modifiers::NONE)],
                ..Default::default()
            },
            |ui| {
                sent = kit::form(ui, |ui| editor.inspector(ui, &engine));
                origin = crate::refusal::take_mark(ui.ctx());
            },
        );
        let operation = sent.ok_or("Enter sent nothing")?;
        assert!(matches!(
            &operation,
            Operation::Instance(InstanceCommand::SetDesignator { designator, .. }) if designator == "R2"
        ));
        let origin = origin.ok_or("the field marked no origin")?;
        assert!(matches!(origin, Origin::Field(_)), "{origin:?}");
        let before = engine.project().clone();
        let error = engine
            .apply(engine.revision(), operation)
            .err()
            .ok_or("a designator in use was accepted")?;
        assert_eq!(engine.project(), &before);
        let message = crate::refusal::shown_error(&error);
        // The app hands it back during the frame that applied it.
        let mut error = Some(error);
        crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            if let Some(error) = error.take() {
                crate::refusal::hand_back(
                    ui.ctx(),
                    crate::refusal::Refused { origin, error },
                    false,
                );
            }
        });
        let (output, again) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(
            again.is_none(),
            "a refused edit is not sent again: {again:?}"
        );
        let texts: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        assert!(texts.contains(&message), "{message} in {texts:?}");
        assert_eq!(editor.draft_reference, "R2", "the typed text is kept");
        // Unclaimed refusals would toast; this one was claimed.
        assert!(crate::refusal::unclaimed(&ctx).is_empty());
        let (output, _) = type_into(&mut editor, &engine, &ctx, "R2", "R9")?;
        assert!(
            !shown(&output).iter().any(|(t, _)| *t == message),
            "editing clears the refusal"
        );
        Ok(())
    }

    /// The position pair commits together: moving from X to Y sends
    /// nothing, leaving the pair sends one `symbol.move_unit` with both.
    #[test]
    fn the_position_pair_commits_together_when_focus_leaves_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let r1 = engine.project().instances[0].id;
        let occurrence = engine.project().occurrences_of(r1).next().ok_or("R1")?.id;
        let mut editor = SchematicEditor::default();
        editor.select(Some(r1), None, engine.project());
        let (_, sent) = type_into(&mut editor, &engine, &ctx, "-12 mm", "-10")?;
        assert!(sent.is_none());
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Tab, egui::Modifiers::NONE)],
        );
        assert!(sent.is_none(), "X to Y stays in the pair: {sent:?}");
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![
                press(egui::Key::A, egui::Modifiers::COMMAND),
                egui::Event::Text("5".into()),
            ],
        );
        assert!(sent.is_none(), "typing sends nothing: {sent:?}");
        let (_, sent) = frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let mut sent: Vec<Operation> = sent.into_iter().collect();
        sent.extend(frame(&mut editor, &engine, &ctx, vec![]).1);
        let [
            Operation::Schematic(SchematicCommand::MoveUnit {
                occurrence: o,
                position,
            }),
        ] = &sent[..]
        else {
            return Err(format!("expected one move, got {sent:?}").into());
        };
        assert_eq!(*o, occurrence);
        assert_eq!(*position, pt([-10.0, 5.0]));
        Ok(())
    }

    #[test]
    fn placing_uses_the_components_first_representation_and_implementation()
    -> sparksmith_core::Result<()> {
        let mut engine = Engine::demo()?;
        let component = engine.project().instances[0].component;
        let (request, unit) = first_choices(engine.project(), component)
            .ok_or_else(|| sparksmith_core::Error::NotFound("choices".into()))?;
        assert_eq!(unit.id, sparksmith_core::UnitId(1));
        assert!(request.physical.is_some());
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                position: Some(pt([30.0, 0.0])),
                ..request
            })),
        )?;
        // The demo holds R1 and R2; the core numbers the next resistor.
        let placed = engine
            .project()
            .instance_by_designator("R3")
            .ok_or_else(|| sparksmith_core::Error::NotFound("R3".into()))?;
        assert_eq!(engine.project().occurrences_of(placed.id).count(), 1);
        Ok(())
    }

    /// Publish r2 of the demo resistor whose terminal 1 can be `passive`
    /// (the design default) or `sense-in`, through public library commands,
    /// and place it as U1. Returns the instance and the `sense-in` ID.
    fn multi_function_instance(
        engine: &mut Engine,
    ) -> Result<(Id, sparksmith_core::FunctionId), Box<dyn std::error::Error>> {
        use sparksmith_core::functions::{Direction, Drive, Function, SignalKind};
        use sparksmith_core::library::{Definition, DraftEdit, TerminalClass};
        use sparksmith_core::{FunctionId, LibraryCommand, Outcome};
        let r1 = engine.project().instances[0].component;
        let id = r1.id;
        if engine.drafts().get(id).is_some() {
            engine.apply(
                engine.revision(),
                Operation::Library(LibraryCommand::DiscardDraft { id }),
            )?;
        }
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DraftFrom {
                revision: r1.erased(),
            }),
        )?;
        let draft = engine.drafts().get(id).cloned().ok_or("no draft")?;
        let mut definition = draft.definition;
        let Definition::Component(component) = &mut definition else {
            return Err("not a component draft".into());
        };
        // New function IDs come from the revision's local ID counter.
        let first = component.next_local;
        component.next_local = first + 2;
        let terminal = component
            .terminals
            .iter_mut()
            .find(|t| t.id == sparksmith_core::TerminalId(1))
            .ok_or("no terminal 1")?;
        terminal.class = TerminalClass::Electrical(TerminalFunctions {
            functions: vec![
                Function {
                    id: FunctionId(first),
                    label: "passive".into(),
                    direction: Direction::Passive,
                    signal: SignalKind::Unspecified,
                    drive: Drive::None,
                    resource_role: None,
                    mux: None,
                    mux_table: None,
                    source: None,
                    electrical: None,
                    output_enable: None,
                },
                Function {
                    id: FunctionId(first + 1),
                    label: "sense-in".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Analog,
                    drive: Drive::None,
                    resource_role: None,
                    mux: None,
                    mux_table: None,
                    source: None,
                    electrical: None,
                    output_enable: None,
                },
            ],
            design_default: Some(FunctionId(first)),
            gpio: None,
            options: Vec::new(),
        });
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Edit {
                edits: vec![DraftEdit {
                    id,
                    meta: draft.meta,
                    definition,
                }],
            }),
        )?;
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![id],
                close: false,
            }),
        )?;
        let r2 = ComponentRef::new(id, sparksmith_core::Revision(2));
        let (request, _) = first_choices(engine.project(), r2).ok_or("no r2 choices")?;
        match engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                designator: Some("U1".into()),
                position: Some(pt([0.0, 20.0])),
                ..request
            })),
        )? {
            Outcome::InstancePlaced { instance, .. } => Ok((instance, FunctionId(first + 1))),
            other => Err(format!("unexpected outcome {other:?}").into()),
        }
    }

    #[test]
    fn choosing_a_pin_function_sends_one_select_functions_that_undo_restores()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let (u1, sense_in) = multi_function_instance(&mut engine)?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        editor.select(Some(u1), None, engine.project());
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        assert!(labels.iter().any(|t| t == "PIN FUNCTIONS"), "{labels:?}");
        // Folded by default; its header opens it.
        assert!(
            !labels.iter().any(|t| t == "Default (passive)"),
            "{labels:?}"
        );
        assert!(click(&mut editor, &engine, &ctx, "PIN FUNCTIONS")?.is_none());
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        // Terminal 2 stays fixed and is listed read-only.
        assert!(labels.iter().any(|t| t == "passive · fixed"), "{labels:?}");

        // Open the dropdown, then pick the alternative function.
        assert!(click(&mut editor, &engine, &ctx, "Default (passive)")?.is_none());
        let mut operations = Vec::new();
        operations.extend(click(&mut editor, &engine, &ctx, "sense-in")?);
        operations.extend(frame(&mut editor, &engine, &ctx, vec![]).1);
        assert_eq!(operations.len(), 1, "{operations:?}");
        let operation = operations.remove(0);
        let Operation::Instance(InstanceCommand::SelectFunctions { instance, edits }) = &operation
        else {
            return Err(format!("expected instance.select_functions, got {operation:?}").into());
        };
        assert_eq!(*instance, u1);
        assert_eq!(
            edits,
            &[FunctionEdit {
                terminal: sparksmith_core::TerminalId(1),
                function: Some(sense_in),
            }]
        );

        let before = engine.project().clone();
        engine.apply(engine.revision(), operation)?;
        let selected = |engine: &Engine| {
            engine
                .project()
                .instance(u1)
                .and_then(|i| i.functions.get(&sparksmith_core::TerminalId(1)).copied())
        };
        assert_eq!(selected(&engine), Some(sense_in));
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(shown(&output).iter().any(|(t, _)| t == "sense-in"));
        engine.undo()?;
        assert_eq!(selected(&engine), None);
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// One frame of the whole Schematic workspace: canvas (with the palette
    /// over it) and the properties panel, as the app lays them out.
    pub(super) fn workspace_frame(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<Operation>) {
        let mut operations = Vec::new();
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0))),
                events,
                ..Default::default()
            },
            |ui| {
                let canvas = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 800.0));
                let panel = Rect::from_min_size(pos2(820.0, 0.0), vec2(360.0, 800.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(canvas), |ui| {
                    operations.extend(editor.canvas(ui, engine));
                });
                ui.scope_builder(egui::UiBuilder::new().max_rect(panel), |ui| {
                    operations.extend(kit::form(ui, |ui| editor.inspector(ui, engine)));
                });
            },
        );
        (output, operations)
    }

    pub(super) fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    pub(super) fn parts_engine() -> Result<Engine, Box<dyn std::error::Error>> {
        Ok(Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project(
                24,
                &sparksmith_core::NewBoard::fixture(),
            )?,
            drafts: Default::default(),
        })?)
    }

    /// Type a query, move with the arrows, Enter places the highlighted
    /// revision through `component.place`; undo removes it again. The
    /// properties panel previews the highlighted row.
    /// A library folder placement lands where a nominal symbol box clears
    /// every drawn symbol, on the sheet grid.
    #[test]
    fn a_folder_placement_point_clears_the_drawn_symbols() -> Result<(), Box<dyn std::error::Error>>
    {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        assert!(!editor.placed_bounds.is_empty());
        let at = editor.place_point();
        for b in editor.placed_bounds.values() {
            let apart = at[0] + PLACE_HALF[0] <= b.min[0]
                || at[0] - PLACE_HALF[0] >= b.max[0]
                || at[1] + PLACE_HALF[1] <= b.min[1]
                || at[1] - PLACE_HALF[1] >= b.max[1];
            assert!(apart, "{at:?} overlaps {b:?}");
        }
        // Inside the view: on screen, the box's centre is within the canvas.
        let screen = Vec2::new(at[0] as f32, -at[1] as f32) * editor.scale + editor.pan;
        assert!(
            screen.x.abs() <= editor.view.x / 2.0 && screen.y.abs() <= editor.view.y / 2.0,
            "{at:?} is off screen ({screen:?} in {:?})",
            editor.view
        );
        for v in at {
            assert!(((v / SHEET_GRID_MM).round() * SHEET_GRID_MM - v).abs() < 1e-9);
        }
        Ok(())
    }

    #[test]
    fn the_place_palette_finds_moves_and_places_through_component_place()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = parts_engine()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        assert!(editor.on_tool("place", &engine).is_none());
        assert!(editor.palette.is_open());
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let (output, _) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::Text("res>=10k pkg:0603".into())],
        );
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        // Ranked by name: 10 kΩ, 1 MΩ, 22 kΩ, each with its key values,
        // revision and four separate badges.
        for name in ["EX-R0603-10K0-F", "EX-R0603-1M00-J", "EX-R0603-22K0-D"] {
            assert!(labels.iter().any(|t| t == name), "{name} in {labels:?}");
        }
        assert!(
            labels
                .iter()
                .any(|t| t == "10 kΩ · ±1% · 0603 · project r1")
        );
        assert!(
            labels.iter().any(|t| t == "sym · fp · 3D · no MPN"),
            "{labels:?}"
        );
        assert!(!labels.iter().any(|t| t == "—MPN"), "{labels:?}");
        assert!(
            labels.iter().any(|t| t == "Resistance ≥ 10 kΩ"),
            "{labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "IN THIS PROJECT  3"),
            "{labels:?}"
        );
        // The COMPONENT preview follows the highlighted (first) row.
        assert_eq!(editor.header(&engine).title, "Place component");
        assert!(
            labels.iter().any(|t| t == "EX-R0603-10K0-F · r1 (latest)"),
            "{labels:?}"
        );

        let (output, _) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        let second = editor.palette.highlighted().ok_or("no highlight")?;
        let name = engine
            .project()
            .library
            .component(second)
            .map(|c| c.meta.name.clone());
        assert_eq!(name.as_deref(), Some("EX-R0603-1M00-J"));
        let preview: Vec<String> = shown(&output)
            .into_iter()
            .filter(|(_, p)| p.x > 820.0)
            .map(|(t, _)| t)
            .collect();
        assert!(
            preview.iter().any(|t| t.starts_with("1 MΩ")),
            "preview {preview:?}"
        );

        let (_, operations) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        let [operation] = &operations[..] else {
            return Err(format!("expected one operation, got {operations:?}").into());
        };
        let Operation::Instance(InstanceCommand::Place(request)) = operation else {
            return Err(format!("expected component.place, got {operation:?}").into());
        };
        assert_eq!(request.component, second);
        assert!(request.physical.is_some());
        assert_eq!(request.designator, None, "the core numbers it");
        assert!(!editor.palette.is_open());
        assert_eq!(editor.tool, Tool::Select);

        let before = engine.project().clone();
        engine.apply(engine.revision(), operation.clone())?;
        let placed = engine.project().instances.last().ok_or("not placed")?;
        assert_eq!(placed.component, second);
        assert_eq!(placed.designator, "R1", "a resistor takes its prefix");
        engine.undo()?;
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    #[test]
    fn shift_enter_keeps_the_palette_and_esc_closes_it_without_placing()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = parts_engine()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        editor.on_tool("place", &engine);
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::Text("hdr".into())],
        );
        for _ in 0..2 {
            let (_, operations) = workspace_frame(
                &mut editor,
                &engine,
                &ctx,
                vec![key(egui::Key::Enter, egui::Modifiers::SHIFT)],
            );
            assert_eq!(operations.len(), 1, "{operations:?}");
            assert!(editor.palette.is_open());
            for operation in operations {
                engine.apply(engine.revision(), operation)?;
            }
        }
        // Both placed the best "hdr" match, each at its own free spot.
        for instance in &engine.project().instances {
            let name = engine
                .project()
                .library
                .component(instance.component)
                .map(|c| c.meta.name.as_str());
            assert_eq!(name, Some("EX-HDR-1X2-001"));
        }
        let [a, b] = &engine.project().occurrences[..] else {
            return Err("expected two occurrences".into());
        };
        assert_ne!(a.position, b.position);
        // Their symbols, pin ends included, keep a gap: no pin lands on
        // the other part's pin.
        let bounds = |o: &sparksmith_core::SymbolOccurrence| {
            unit_of(engine.project(), o)
                .map(|unit| symbol_bounds(unit, schematic::occurrence_transform(o)))
        };
        let (Some(first), Some(second)) = (bounds(a), bounds(b)) else {
            return Err("no symbol bounds".into());
        };
        assert!(
            !first.expand(1.0).intersects(second),
            "{first:?} touches {second:?}"
        );
        // A typing error shows inline and Enter does nothing.
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::Text(" V>=10k".into())],
        );
        let (output, operations) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(operations.is_empty());
        assert!(
            shown(&output)
                .iter()
                .any(|(t, _)| t == "V>=10k: 10 k has no unit of voltage"),
            "no inline parse error"
        );
        let revision = engine.revision();
        let (_, operations) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(operations.is_empty());
        assert!(!editor.palette.is_open());
        assert_eq!(editor.tool, Tool::Select);
        assert_eq!(engine.revision(), revision);
        Ok(())
    }

    /// Hover, press and release at `at` over three frames; returns the
    /// operations of all three.
    fn click_at(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        at: Pos2,
    ) -> (Vec<String>, Vec<Operation>) {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut operations = Vec::new();
        let mut labels = Vec::new();
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![button(true)],
            vec![button(false)],
        ] {
            let (output, ops) = workspace_frame(editor, engine, ctx, events);
            operations.extend(ops);
            labels = shown(&output).into_iter().map(|(t, _)| t).collect();
        }
        (labels, operations)
    }

    /// Two fingers pan the sheet and never zoom; a pinch zooms about the
    /// pointer, which keeps its sheet point.
    #[test]
    fn two_fingers_pan_the_sheet_and_a_pinch_zooms_about_the_pointer()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::navigation::tests::swipe;
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let at = pos2(300.0, 260.0);
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::PointerMoved(at)],
        );
        let (scale, pan) = (editor.scale, editor.pan);
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            swipe(vec2(-5.0, 8.0), egui::Modifiers::NONE, 2),
        );
        assert_eq!(editor.scale, scale, "two fingers must not zoom");
        assert_eq!(editor.pan - pan, vec2(-10.0, 16.0));
        // The sheet point under the pointer, relative to the canvas centre.
        let centre = pos2(400.0, 400.0);
        let sheet = |e: &SchematicEditor| (at - centre - e.pan) / e.scale;
        let before = sheet(&editor);
        workspace_frame(&mut editor, &engine, &ctx, vec![egui::Event::Zoom(1.5)]);
        assert!(
            (editor.scale - scale * 1.5).abs() < 1e-4,
            "{}",
            editor.scale
        );
        assert!((sheet(&editor) - before).length() < 1e-4);
        Ok(())
    }

    /// Clicking a row picks it: the palette closes, the Place tool is armed
    /// with that revision, and one click on the sheet places it once.
    #[test]
    fn clicking_a_row_arms_place_and_the_sheet_click_places_it_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = parts_engine()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        editor.on_tool("place", &engine);
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::Text("EX-C0402".into())],
        );
        let (output, _) = workspace_frame(&mut editor, &engine, &ctx, vec![]);
        // The last row label on the canvas side (the preview's copy of the
        // name is in the panel, right of x = 800).
        let (_, at) = shown(&output)
            .into_iter()
            .rfind(|(t, p)| t.starts_with("EX-C0402") && p.x < 800.0)
            .ok_or("no row")?;
        let row = at + vec2(4.0, 4.0);
        let (_, operations) = click_at(&mut editor, &engine, &ctx, row);
        assert!(
            operations.is_empty(),
            "a pick places nothing: {operations:?}"
        );
        assert!(!editor.palette.is_open());
        assert_eq!(editor.tool, Tool::Place);
        let picked = editor.component.ok_or("nothing armed")?;
        let name = engine
            .project()
            .library
            .component(picked)
            .map(|c| c.meta.name.clone())
            .ok_or("unknown component")?;
        assert!(name.starts_with("EX-C0402"), "{name}");
        // Release the pointer elsewhere, then click an empty spot.
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let (_, operations) = click_at(&mut editor, &engine, &ctx, pos2(120.0, 680.0));
        let [Operation::Instance(InstanceCommand::Place(request))] = &operations[..] else {
            return Err(format!("expected one component.place, got {operations:?}").into());
        };
        assert_eq!(request.component, picked);
        assert_eq!(editor.tool, Tool::Place);
        let [operation] = &operations[..] else {
            return Err("one operation".into());
        };
        let mut engine = engine;
        match engine.apply(engine.revision(), operation.clone())? {
            sparksmith_core::Outcome::InstancePlaced { designator, .. } => {
                assert_eq!(designator, "C1")
            }
            other => return Err(format!("unexpected outcome {other:?}").into()),
        }
        Ok(())
    }

    /// Press at `from`, move to `to` and release over five frames; returns
    /// every operation.
    fn drag_between(
        editor: &mut SchematicEditor,
        engine: &Engine,
        ctx: &egui::Context,
        from: Pos2,
        to: Pos2,
    ) -> Vec<Operation> {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut operations = Vec::new();
        for events in [
            vec![egui::Event::PointerMoved(from)],
            vec![button(from, true)],
            vec![egui::Event::PointerMoved(from + (to - from) * 0.5)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(to, false)],
        ] {
            operations.extend(workspace_frame(editor, engine, ctx, events).1);
        }
        operations
    }

    /// The sheet draws what core resolves for each occurrence (designator,
    /// name, pin names and numbers, the shown value) and picks through the
    /// core hit test: the body and its text select, empty sheet does not.
    #[test]
    fn the_sheet_draws_and_picks_symbols_through_core_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let r1 = engine.project().instances[0].id;
        let (output, _) = workspace_frame(&mut editor, &engine, &ctx, vec![]);
        // The page frame's zone references ("1", "A") are not pin
        // numbers: text drawn where a frame text is anchored is left out.
        let view = symbol_view::View {
            origin: pos2(400.0, 400.0) + editor.pan,
            scale: editor.scale,
        };
        let frame: Vec<(String, Pos2)> = editor
            .scene
            .as_ref()
            .map(|s| {
                s.frame
                    .texts
                    .iter()
                    .map(|t| (t.text.clone(), view.screen(t.at)))
                    .collect()
            })
            .unwrap_or_default();
        let canvas: Vec<String> = shown(&output)
            .into_iter()
            .filter(|(_, p)| p.x < 800.0)
            .filter(|(t, p)| !frame.iter().any(|(f, q)| f == t && q.distance(*p) < 3.0))
            .map(|(t, _)| t)
            .collect();
        for text in ["R1", "R2", "10 kΩ"] {
            assert!(canvas.iter().any(|t| t == text), "{text} in {canvas:?}");
        }
        // The value slot shows the value, never the component's name.
        assert!(!canvas.iter().any(|t| t == "Resistor"), "{canvas:?}");
        // Two-terminal passives hide their pin numbers.
        assert!(!canvas.iter().any(|t| t == "1" || t == "2"), "{canvas:?}");
        // 12 px/mm about the canvas centre (400, 400): R1 sits at (−12, 0).
        let r1_body = pos2(400.0 - 12.0 * 12.0, 400.0);
        click_at(&mut editor, &engine, &ctx, r1_body);
        assert_eq!(editor.selected_instance(), Some(r1));
        click_at(&mut editor, &engine, &ctx, pos2(600.0, 650.0));
        assert_eq!(editor.selected_instance(), None);
        // The designator above the body (bottom at 1.5 mm) picks it too.
        click_at(&mut editor, &engine, &ctx, r1_body + vec2(0.0, -2.2 * 12.0));
        assert_eq!(editor.selected_instance(), Some(r1));
        // What is drawn is what is picked: both ends of the value in the
        // slot below the body.
        let occurrence = engine.project().occurrences_of(r1).next().ok_or("R1")?.id;
        let placed = schematic::placed_unit(engine.project(), occurrence)?;
        let m = TextMetric::default();
        let value = placed
            .texts
            .iter()
            .find(|t| t.text == "10 kΩ")
            .ok_or("value")?
            .bounds(m);
        let sheet = |p: Point| pos2(400.0 + p[0] as f32 * 12.0, 400.0 - p[1] as f32 * 12.0);
        for p in [
            [value.min[0] + 0.1, (value.min[1] + value.max[1]) / 2.0],
            [value.max[0] - 0.1, (value.min[1] + value.max[1]) / 2.0],
            [-12.0, (value.min[1] + value.max[1]) / 2.0],
        ] {
            click_at(&mut editor, &engine, &ctx, pos2(600.0, 650.0));
            assert_eq!(editor.selected_instance(), None);
            click_at(&mut editor, &engine, &ctx, sheet(p));
            assert_eq!(editor.selected_instance(), Some(r1), "click at {p:?}");
        }
        Ok(())
    }

    /// Dragging an occurrence moves its origin onto the symbol grid, so its
    /// on-grid pins stay on the grid; the move is one symbol.move_unit.
    #[test]
    fn dragged_occurrences_snap_to_the_symbol_grid() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let from = pos2(400.0 - 12.0 * 12.0, 400.0);
        // +1.1 mm right, +0.6 mm down: nearest 2.5 mm point is (−10, 0).
        let operations = drag_between(&mut editor, &engine, &ctx, from, from + vec2(13.0, 7.0));
        let [Operation::Schematic(SchematicCommand::MoveUnit { position, .. })] = &operations[..]
        else {
            return Err(format!("expected one move, got {operations:?}").into());
        };
        assert_eq!(*position, pt([-10.0, 0.0]));
        let grid = engine.drafts().grid.symbol_mm();
        assert!(
            position
                .to_mm_f64()
                .iter()
                .all(|v| ((v / grid).round() * grid - v).abs() < 1e-9)
        );
        Ok(())
    }

    /// Dragging a wired part up keeps its wire orthogonal: the straight wire
    /// between the demo's resistors gets one corner instead of slanting.
    #[test]
    fn dragging_a_part_keeps_its_wires_orthogonal() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let from = pos2(400.0 - 12.0 * 12.0, 400.0);
        // 5 mm up at 12 px/mm.
        let operations = drag_between(&mut editor, &engine, &ctx, from, from + vec2(0.0, -60.0));
        let [operation] = &operations[..] else {
            return Err(format!("expected one move, got {operations:?}").into());
        };
        engine.apply(engine.revision(), operation.clone())?;
        let project = engine.project();
        let [wire] = &project.wires[..] else {
            return Err("expected one wire".into());
        };
        let path = schematic::wire_path(project, wire).ok_or("path")?;
        assert_eq!(path.len(), 3, "one corner: {path:?}");
        assert!(
            path.windows(2)
                .all(|s| (s[0][0] - s[1][0]).abs() < 1e-9 || (s[0][1] - s[1][1]).abs() < 1e-9),
            "{path:?}"
        );
        Ok(())
    }

    /// Cmd/Ctrl+R turns and Shift+X mirrors the selected occurrence, each one
    /// `symbol.orient_unit` that undo reverts; the Arrange buttons send the
    /// same operation, the properties show the stored orientation, and the
    /// sheet draws and picks the turned pins where core places them.
    #[test]
    fn rotate_and_mirror_orient_the_selected_occurrence_in_one_step()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let r1 = engine.project().instances[0].id;
        let occurrence = engine.project().occurrences_of(r1).next().ok_or("R1")?.id;
        let before = engine.project().clone();
        let arrange = |editor: &mut SchematicEditor, engine: &Engine| {
            let ribbon = editor.ribbon(engine);
            ribbon
                .groups
                .iter()
                .find(|g| g.label == "Arrange")
                .map(|g| {
                    g.tools
                        .iter()
                        .map(|t| (t.label, t.enabled))
                        .collect::<Vec<_>>()
                })
        };
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(
            arrange(&mut editor, &engine),
            Some(vec![("Rotate", false), ("Mirror", false)])
        );
        // Nothing selected: the keys are left for others.
        let (_, ops) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::R, egui::Modifiers::COMMAND)],
        );
        assert!(ops.is_empty());
        let r1_body = pos2(400.0 - 12.0 * 12.0, 400.0);
        let (labels, _) = click_at(&mut editor, &engine, &ctx, r1_body);
        assert_eq!(editor.selected_instance(), Some(r1));
        for row in ["Rotation", "0°", "Mirror"] {
            assert!(labels.iter().any(|l| l == row), "{row} in {labels:?}");
        }
        assert_eq!(
            arrange(&mut editor, &engine),
            Some(vec![("Rotate", true), ("Mirror", true)])
        );
        let (_, ops) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::R, egui::Modifiers::COMMAND)],
        );
        let expected = Operation::Schematic(SchematicCommand::OrientUnit {
            occurrence,
            rotation: Rotation::R90,
            mirror: false,
        });
        assert_eq!(
            serde_json::to_value(&ops)?,
            serde_json::to_value([&expected])?
        );
        assert_eq!(
            serde_json::to_value(editor.on_tool("rotate", &engine))?,
            serde_json::to_value(Some(&expected))?
        );
        engine.apply(engine.revision(), expected)?;
        // R1 at (−12, 0) turned: pin 1 at (−12, −5), 5 mm below on screen.
        let (output, _) = workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        assert!(labels.iter().any(|l| l == "90°"), "{labels:?}");
        let pin_one = pos2(400.0 - 12.0 * 12.0, 400.0 + 4.5 * 12.0);
        let (_, ops) = workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![key(egui::Key::X, egui::Modifiers::SHIFT)],
        );
        let [
            op @ Operation::Schematic(SchematicCommand::OrientUnit {
                rotation, mirror, ..
            }),
        ] = &ops[..]
        else {
            return Err(format!("expected one orient, got {ops:?}").into());
        };
        assert_eq!((*rotation, *mirror), (Rotation::R90, true));
        engine.apply(engine.revision(), op.clone())?;
        let placed = schematic::placed_unit(engine.project(), occurrence)?;
        let end = placed
            .pins
            .iter()
            .find(|p| p.terminal == sparksmith_core::TerminalId(1))
            .ok_or("pin 1")?
            .end;
        assert_eq!(end, [-12.0, -5.0]);
        // The wire tool picks the turned pin where it is drawn.
        editor.on_tool("wire", &engine);
        click_at(&mut editor, &engine, &ctx, pin_one);
        assert_eq!(
            editor.wire.as_ref().map(|d| d.from),
            Some(WireTarget::Terminal(Endpoint {
                instance: r1,
                terminal: sparksmith_core::TerminalId(1)
            }))
        );
        engine.undo()?;
        engine.undo()?;
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// A row with no symbol to place keeps the palette open with a notice;
    /// Enter and a click choose nothing.
    #[test]
    fn a_row_without_a_symbol_keeps_the_palette_open_with_a_notice()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = parts_engine()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut palette = PlacePalette::default();
        palette.open();
        let run = |palette: &mut PlacePalette, events: Vec<egui::Event>| {
            let mut action = None;
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let area = ui.max_rect();
                    action = palette.show(ui, area, &engine, &|_| false);
                },
            );
            (output, action)
        };
        run(&mut palette, vec![]);
        run(&mut palette, vec![egui::Event::Text("hdr".into())]);
        let (output, action) = run(
            &mut palette,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(action, None);
        assert!(palette.is_open());
        let (output, _) = if shown(&output)
            .iter()
            .any(|(t, _)| t.ends_with("has no symbol to place."))
        {
            (output, None)
        } else {
            run(&mut palette, vec![])
        };
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        assert!(
            labels
                .iter()
                .any(|t| t == "EX-HDR-1X2-001 has no symbol to place."),
            "{labels:?}"
        );
        // Nothing can be placed, so the footer drops the Enter hints.
        assert!(
            labels.iter().any(|t| t == "↑↓ move   Esc close"),
            "{labels:?}"
        );
        Ok(())
    }

    /// One card, one subject: the sheet, an instance and a wire each name
    /// their own subject; an instance and a wire have a footer (Remove…,
    /// Disconnect wire…), the sheet none; the issue slot counts what
    /// `project.issues` reports on the subject in the Schematic area.
    #[test]
    fn each_subject_has_its_own_card_footer_and_issue_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::issues::{IssueArea, IssueScope};
        let (engine, r3) = with_unwired()?;
        let mut editor = SchematicEditor::default();
        let sheet = editor.inspector_card(&engine);
        assert_eq!(sheet.header.title, "Sheet");
        assert!(!sheet.footer);
        let QueryResult::Issues(report) = engine.query(Query::Issues {
            scope: IssueScope::Area {
                area: IssueArea::Schematic,
            },
        })?
        else {
            return Err("not an issue report".into());
        };
        let slot = sheet.issues.ok_or("the sheet has a slot")?;
        assert_eq!(slot.counts, report.counts);
        // Night round 4: it counts every sheet, so it does not say "on this
        // sheet" for issues on another page.
        assert_eq!(slot.label, "in the schematic");
        assert!(slot.whole);
        assert!(!slot.is_empty(), "the unwired R3 has issues");

        editor.select_instance(Some(r3), engine.project());
        let card = editor.inspector_card(&engine);
        assert_eq!(card.header.kind, "Instance");
        assert!(card.header.title.starts_with("R3"), "{}", card.header.title);
        assert!(card.footer);
        assert_ne!(card.subject, sheet.subject);
        let slot = card.issues.ok_or("an instance has a slot")?;
        assert_eq!(slot.label, "on R3");
        let on_r3 = report
            .rows
            .iter()
            .filter(|r| {
                r.objects().any(|o| match o {
                    ObjectRef::Instance { id }
                    | ObjectRef::Pad { instance: id, .. }
                    | ObjectRef::Unit { instance: id, .. }
                    | ObjectRef::Property { instance: id, .. } => *id == r3,
                    ObjectRef::Terminal { endpoint } => endpoint.instance == r3,
                    _ => false,
                })
            })
            .count();
        let c = slot.counts;
        assert_eq!(c.error + c.warning + c.to_do + c.info, on_r3);
        assert!(on_r3 > 0);

        let wire = engine.project().wires[0].id;
        let net = engine
            .project()
            .net_of(
                engine.project().wires[0]
                    .from
                    .terminal()
                    .ok_or("terminal end")?,
            )
            .ok_or("net")?;
        editor.select(None, None, engine.project());
        editor.selected_wire = Some(wire);
        let card = editor.inspector_card(&engine);
        assert_eq!(card.header.kind, "Net");
        assert_eq!(card.header.title, net.name);
        assert!(card.footer);
        assert_eq!(
            card.issues.ok_or("a net has a slot")?.label,
            format!("on {}", net.name)
        );

        editor.on_tool("place", &engine);
        let card = editor.inspector_card(&engine);
        assert_eq!(card.header.title, "Place component");
        assert!(!card.footer);
        assert!(card.issues.is_none(), "a command has no slot");
        Ok(())
    }

    /// The footer's Remove… and Disconnect wire… open the update review;
    /// nothing changes until it is applied.
    #[test]
    fn footer_actions_open_the_review() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let before = engine.project().clone();
        let mut editor = SchematicEditor::default();
        editor.select_instance(Some(engine.project().instances[0].id), engine.project());
        assert!(click(&mut editor, &engine, &ctx, "Remove…")?.is_none());
        assert!(editor.update.is_open());
        assert_eq!(editor.header(&engine).title, "Review change");
        let mut editor = SchematicEditor {
            selected_wire: Some(engine.project().wires[0].id),
            ..Default::default()
        };
        assert!(click(&mut editor, &engine, &ctx, "Disconnect wire…")?.is_none());
        assert!(editor.update.is_open());
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// Precision run finding 2: Delete and Backspace on a selected part open
    /// the review its card's Remove… opens; nothing changes until it is
    /// applied. A focused card field keeps the key.
    #[test]
    fn delete_and_backspace_open_the_remove_review() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let before = engine.project().clone();
        let instance = engine.project().instances[0].id;
        let canvas = |editor: &mut SchematicEditor, events: Vec<egui::Event>| {
            let mut out = None;
            crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 700.0))),
                    events,
                    ..Default::default()
                },
                |ui| out = editor.canvas(ui, &engine),
            );
            out
        };
        for key in [egui::Key::Delete, egui::Key::Backspace] {
            let mut editor = SchematicEditor::default();
            editor.select_instance(Some(instance), engine.project());
            canvas(&mut editor, vec![]);
            assert!(canvas(&mut editor, vec![press(key, egui::Modifiers::NONE)]).is_none());
            assert!(editor.update.is_open(), "{key:?}");
            assert_eq!(editor.header(&engine).title, "Review change");
        }
        let mut editor = SchematicEditor::default();
        editor.select_instance(Some(instance), engine.project());
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique("a card field")));
        canvas(
            &mut editor,
            vec![press(egui::Key::Backspace, egui::Modifiers::NONE)],
        );
        assert!(!editor.update.is_open(), "typing keeps Backspace");
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// The Net card names its members by designator and terminal; a member
    /// selects its instance. The WIRE section names both ends.
    #[test]
    fn the_net_card_lists_members_that_select_their_instance()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let wire = engine.project().wires[0].clone();
        let mut editor = SchematicEditor {
            selected_wire: Some(wire.id),
            ..Default::default()
        };
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let labels: Vec<String> = shown(&output).into_iter().map(|(t, _)| t).collect();
        let from = end_label(engine.project(), wire.from);
        let to = end_label(engine.project(), wire.to);
        for text in [
            "NET",
            "Members",
            "WIRE",
            "From",
            "To",
            from.as_str(),
            to.as_str(),
        ] {
            assert!(labels.iter().any(|t| t == text), "{text} in {labels:?}");
        }
        assert!(!from.contains('?'), "{from}");
        // The member row (the second copy of the label; the first is From).
        let rows: Vec<Pos2> = shown(&output)
            .into_iter()
            .filter(|(t, _)| *t == to)
            .map(|(_, p)| p)
            .collect();
        let at = *rows.first().ok_or("no member row")?;
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::PointerMoved(at), press(true)],
        );
        frame(&mut editor, &engine, &ctx, vec![press(false)]);
        assert_eq!(
            editor.selected_instance(),
            wire.to.terminal().map(|e| e.instance)
        );
        Ok(())
    }

    /// The sheet card counts unresolved parts and opens Resolve parts; the
    /// Checks section and the ribbon's Check are gone (findings are in
    /// Issues); help is the canvas hint, not card text.
    #[test]
    fn the_sheet_card_counts_unresolved_parts_and_has_no_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        let (output, _) = workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let texts = shown(&output);
        let panel: Vec<&str> = texts
            .iter()
            .filter(|(_, p)| p.x > 820.0)
            .map(|(t, _)| t.as_str())
            .collect();
        let unresolved = sheet_card::unresolved_parts(engine.project());
        assert_eq!(
            unresolved,
            engine.project().instances.len(),
            "demo has no Parts"
        );
        assert!(panel.contains(&"Parts"), "{panel:?}");
        let count = format!("{unresolved} unresolved");
        assert!(panel.contains(&count.as_str()), "{panel:?}");
        assert!(!panel.contains(&"CHECKS"), "{panel:?}");
        assert!(
            texts
                .iter()
                .any(|(t, p)| p.x < 800.0 && t == "Click to select · drag to move · P places"),
            "no canvas hint"
        );
        let ribbon = editor.ribbon(&engine);
        assert!(
            ribbon
                .groups
                .iter()
                .flat_map(|g| &g.tools)
                .all(|t| t.id != "check"),
            "Check moved to Issues"
        );
        assert!(click(&mut editor, &engine, &ctx, "Resolve parts…")?.is_none());
        assert!(editor.resolve.is_open());
        Ok(())
    }

    /// Beta.2 QA S1-10: the sheet card's "N unresolved" counts the parts
    /// Issues lists as needing a Part: on the shipped example (whose
    /// fiducials and mounting holes are kept off the bill of materials) the
    /// two agree.
    #[test]
    fn unresolved_parts_agree_with_issues() -> Result<(), Box<dyn std::error::Error>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        let mut engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let project = engine.project();
        let report = engine.issue_report()?;
        let mut listed = std::collections::BTreeSet::new();
        for row in &report.rows {
            for finding in std::iter::once(&row.finding).chain(&row.also) {
                if finding.code.as_str().starts_with("purchasing.") {
                    for object in &finding.objects {
                        if let sparksmith_core::ObjectRef::Instance { id } = object {
                            listed.insert(*id);
                        }
                    }
                }
            }
        }
        let off_bom = project
            .instances
            .iter()
            .filter(|i| !sparksmith_core::completeness::assembly(project, i).purchasing)
            .count();
        assert!(off_bom > 0, "the example keeps parts off the BOM");
        assert_eq!(sheet_card::unresolved_parts(project), listed.len());
        Ok(())
    }

    /// A located instance is brought into view: the canvas centres it.
    #[test]
    fn a_located_instance_is_framed_on_the_canvas() -> Result<(), Box<dyn std::error::Error>> {
        use crate::issues::Locate;
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let r2 = engine
            .project()
            .instance_by_designator("R2")
            .ok_or("R2")?
            .id;
        let occurrence = engine.project().occurrences_of(r2).next().ok_or("R2")?.id;
        let bounds = *editor.placed_bounds.get(&occurrence).ok_or("bounds")?;
        assert!(editor.locate(&engine, &[ObjectRef::Instance { id: r2 }]));
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let [x, y] = bounds.center();
        let screen = Vec2::new(x as f32, -(y as f32)) * editor.scale + editor.pan;
        assert!(screen.length() < 1.0, "R2 is {screen:?} from the centre");
        assert_eq!(editor.selected_instance(), Some(r2));
        Ok(())
    }

    /// With the palette closed, the Place tool's card previews the armed
    /// COMPONENT and offers Find component…, which reopens the palette; the
    /// canvas hint names what a click places.
    #[test]
    fn the_armed_place_card_previews_the_component() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = SchematicEditor::default();
        editor.on_tool("place", &engine);
        editor.palette.close();
        // The card arms the latest component on its first frame.
        workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let (output, _) = workspace_frame(&mut editor, &engine, &ctx, vec![]);
        let texts = shown(&output);
        let panel: Vec<&str> = texts
            .iter()
            .filter(|(_, p)| p.x > 820.0)
            .map(|(t, _)| t.as_str())
            .collect();
        for text in ["COMPONENT", "Resistor · r1 (latest)", "Find component…"] {
            assert!(panel.contains(&text), "{text} in {panel:?}");
        }
        assert!(
            texts
                .iter()
                .any(|(t, p)| p.x < 800.0 && t == "Click to place Resistor · Esc ends"),
            "no canvas hint"
        );
        assert_eq!(editor.header(&engine).title, "Place component");
        let at = texts
            .iter()
            .find(|(t, _)| t == "Find component…")
            .map(|(_, p)| *p)
            .ok_or("no button")?;
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        workspace_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::PointerMoved(at), press(true)],
        );
        workspace_frame(&mut editor, &engine, &ctx, vec![press(false)]);
        assert!(editor.palette.is_open());
        Ok(())
    }

    /// C14: zoomed out to `SCALE_MIN`, the schematic canvas grid must thin its
    /// dot spacing and bound total dots instead of painting hundreds of
    /// thousands of circles per frame.
    #[test]
    fn low_zoom_grid_is_thinned_and_capped() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::showcase()?;
        let mut editor = SchematicEditor {
            scale: SCALE_MIN,
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1920.0, 1080.0),
            )),
            ..Default::default()
        };
        let output = crate::test_frame::run(&ctx, raw, |ui| {
            editor.canvas(ui, &engine);
        });
        let circles: usize = output
            .shapes
            .iter()
            .filter(|s| matches!(s.shape, egui::Shape::Circle(_)))
            .count();
        assert!(
            circles < 25_000,
            "zoomed-out schematic grid painted {circles} circles in one frame"
        );
        Ok(())
    }

    /// Bus tool draws a thick bus spine + label badge, and BusEntry tool
    /// places 45-degree stubs while auto-incrementing vector and harness members.
    #[test]
    fn bus_tool_and_auto_incrementing_bus_entry_tool() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::default();
        let mut editor = SchematicEditor::default();

        // 1. Arm Tool::Bus and place DATA[0..7] with two clicks.
        assert!(editor.on_tool("bus", &engine).is_none());
        assert_eq!(editor.tool, Tool::Bus);
        assert_eq!(editor.drafts.bus_spec, "DATA[0..7]");
        assert!(
            editor
                .bus_tool_click(engine.project(), [0.0, 0.0])
                .is_none()
        );
        let add_bus = editor
            .bus_tool_click(engine.project(), [30.0, 0.0])
            .ok_or("expected AddBus operation")?;
        engine.apply(engine.revision(), add_bus)?;
        assert_eq!(engine.project().buses.len(), 1);
        let bus = &engine.project().buses[0];
        let drawing = sparksmith_core::schematic::scene::bus(bus);
        assert!(
            drawing
                .strokes
                .iter()
                .any(|s| s.width >= sparksmith_core::schematic::scene::BUS_MM),
            "expected distinct thicker bus stroke"
        );
        assert!(
            drawing.texts.iter().any(|t| t.text == "DATA[0..7]"),
            "expected bus label badge"
        );

        // 2. Arm Tool::BusEntry and verify DATA[0] -> DATA[1] -> DATA[2] auto-increment.
        assert!(editor.on_tool("bus-entry", &engine).is_none());
        assert_eq!(editor.tool, Tool::BusEntry);
        assert_eq!(editor.drafts.bus_entry_member, "DATA[0]");

        let op0 = editor
            .bus_entry_click(engine.project(), [5.0, 0.0])
            .ok_or("expected first BusEntry")?;
        assert_eq!(editor.drafts.bus_entry_member, "DATA[1]");
        engine.apply(engine.revision(), op0)?;

        let op1 = editor
            .bus_entry_click(engine.project(), [10.0, 0.0])
            .ok_or("expected second BusEntry")?;
        assert_eq!(editor.drafts.bus_entry_member, "DATA[2]");
        engine.apply(engine.revision(), op1)?;

        let members: Vec<&str> = engine
            .project()
            .bus_entries
            .iter()
            .map(|e| e.member.as_str())
            .collect();
        assert_eq!(members, vec!["DATA[0]", "DATA[1]"]);

        // 3. Define harness SPI1{SCK,MOSI,MISO,CS}, place a harness bus, and step all 4 members.
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::DefineHarness {
                name: "SPI1".into(),
                members: vec![
                    sparksmith_core::HarnessMember::signal("SCK"),
                    sparksmith_core::HarnessMember::signal("MOSI"),
                    sparksmith_core::HarnessMember::signal("MISO"),
                    sparksmith_core::HarnessMember::signal("CS"),
                ],
            }),
        )?;
        assert!(editor.on_tool("bus", &engine).is_none());
        editor.drafts.bus_spec = "SPI1".into();
        assert!(
            editor
                .bus_tool_click(engine.project(), [0.0, 20.0])
                .is_none()
        );
        let add_spi = editor
            .bus_tool_click(engine.project(), [30.0, 20.0])
            .ok_or("expected AddBus for SPI1")?;
        engine.apply(engine.revision(), add_spi)?;
        assert_eq!(editor.drafts.bus_entry_member, "SPI1.SCK");

        assert!(editor.on_tool("bus-entry", &engine).is_none());
        let expected_spi = ["SPI1.SCK", "SPI1.MOSI", "SPI1.MISO", "SPI1.CS"];
        for (i, want) in expected_spi.iter().enumerate() {
            assert_eq!(editor.drafts.bus_entry_member, *want);
            let op = editor
                .bus_entry_click(engine.project(), [5.0 + i as f64 * 5.0, 20.0])
                .ok_or("expected harness BusEntry")?;
            engine.apply(engine.revision(), op)?;
        }
        assert_eq!(editor.drafts.bus_entry_member, "SPI1.SCK");
        let spi_placed: Vec<&str> = engine
            .project()
            .bus_entries
            .iter()
            .skip(2)
            .map(|e| e.member.as_str())
            .collect();
        assert_eq!(spi_placed, expected_spi);

        // Render one headless frame to verify painting buses and bus entries does not panic.
        let ctx = egui::Context::default();
        let _ = workspace_frame(&mut editor, &engine, &ctx, Vec::new());
        Ok(())
    }
}
