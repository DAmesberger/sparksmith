//! PCB content for Solidcraft's shared shell. Controls follow upstream
//! ui_kit/layout.rs and fields.rs; gesture previews commit on release, following
//! drag_snap.rs. The root owns the native Solidcraft viewport and its camera.
//!
//! Layout draws only what core places ([`layout::placed_pads`],
//! [`layout::placed_graphics`]) and picks through core queries
//! ([`layout::pick_pad`], [`layout::pick_graphic`]); it never decides pad or
//! graphic geometry. The cached board is rebuilt per document revision, not
//! on selection, layer or camera changes.
use crate::kit::{
    self,
    card::{CardResponse, Inspector, IssueSlot, Region, Subject},
};
use crate::refusal::{self, Origin};
use crate::symbol_view::{self, View};
use egui::{Align2, Color32, FontId, PointerButton, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2};
use sparksmith_core::{
    CopperLayer, Engine, Id, Layer, ObjectRef, Operation, Placement, Point, Project, Via,
    geometry::{Bounds, Shape as CoreShape, Transform2},
    instances::{self, blocks::BlockCommand},
    issues::{IssueArea, IssueScope},
    layout::{
        self, BoardDrawing, CopperGraph, LayoutCommand, PlacedGraphic, PlacedHole, PlacedItem,
        PlacedPad, WorldPad,
    },
    library::{PadKind, PlacedText, TextMetric},
    model::board::BoardFeatureId,
    updates::Change,
};
use sparksmith_ui::theme::{self as theme, Tokens};
use std::collections::BTreeSet;
use std::sync::Arc;

mod blocks;
mod board_card;
pub(crate) mod board_shape;
mod board_shape_ui;
mod commands;
mod copper_paint;
pub(crate) use commands::LAYER_KEYS;
pub(crate) use commands::shape_tool_entries;
pub(crate) use route_tool::ROUTE_KEYS;
pub(crate) use tune_tool::TUNE_KEYS;
mod dimensions;
mod edge_card;
mod fill_card;
mod fill_paint;
#[cfg(test)]
mod fill_tests;
mod fill_tool;
mod floorplan_colors;
mod floorplan_paint;
mod plan_card;
#[cfg(test)]
mod plan_ui_tests;
pub use plan_card::{
    FloorplanSelection, format_fact_ref, proposal_kind_badge, proposal_status_note,
};
mod group;
mod keepout_tool;
mod pad_fill_card;
mod pin_swap;
#[cfg(test)]
mod pin_swap_tests;
mod text_tool;
pub use group::Group;
mod hold_mark;
#[cfg(test)]
mod hold_tests;
mod hover_card;
mod impedance_view;
mod layer_focus;
mod legend_edit;
mod menu;
#[cfg(test)]
use layer_focus::OTHER_SHADE;
use layer_focus::{FAR_SHADE, LayerFocus, Look};
#[cfg(test)]
use sparksmith_ui::fonts;
use sparksmith_ui::ui_kit::type_face;
#[cfg(test)]
mod layer_focus_tests;
pub(crate) mod net_classes;
#[cfg(test)]
mod net_picker_tests;
#[cfg(test)]
mod pair_tests;
mod pair_tool;
mod part_place;
pub use part_place::board_part;
mod parts_table;
#[cfg(test)]
pub use parts_table::Tab as TableTab;
mod datum_paint;
mod interface_card;
pub(crate) use interface_card::{
    PendingRerouteBatch, apply_reroute_batch, plan_reroute_operations, reroute_outcome_toast,
};
mod interface_host;
#[cfg(test)]
mod interface_tests;
#[cfg(test)]
mod pick_tests;
mod placement_card;
mod production;
pub(crate) use production::report_summary;
#[cfg(test)]
pub(crate) mod raster_tests;
mod route_card;
#[cfg(test)]
mod route_entry_tests;
#[cfg(test)]
mod route_tests;
pub(crate) mod route_tool;
mod rules_panel;
#[cfg(test)]
mod shove_tests;
mod signal_card;
mod stack_section;
mod stackup_panel;
mod stackup_picker;
mod text_card;
mod track_drag;
#[cfg(test)]
mod track_drag_tests;
mod tune_tool;
mod variants_card;
pub use rules_panel::{RuleTopic, rule_text, topic_for as rule_topic_for};
#[cfg(test)]
pub(crate) use variants_card::tests as variant_fixtures;
mod track_card;
mod via_card;
#[cfg(test)]
mod via_tests;

/// How close to the canvas edge a located object may sit before the view
/// pans to it, in points.
const REVEAL_MARGIN: f32 = 24.0;

/// Scroll and pinch zoom limits, relative to the board fitting the canvas.
const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.2..=12.0;
/// What [`PcbEditor::needs_profile`] says Edit shape could not do.
const EDIT_SHAPE: &str = "Can't edit the shape";

/// Which view of the PCB workspace is active (`Layout | Floorplan | 3D`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PcbMode {
    #[default]
    Layout,
    Floorplan,
    ThreeD,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tool {
    #[default]
    Select,
    Route,
    /// Place a through via on a net.
    Via,
    /// Draw a copper fill's outline.
    Fill,
    /// Draw a board keepout's outline (`keepout_tool`).
    Keepout,
    /// Place text on the board's silkscreen (`text_tool`).
    Text,
    /// Meander a track segment to its length target (`tune_tool`).
    Tune,
    /// Dimension a part to a face, edge, hole or board edge, in Layout or
    /// 3D (`dimensions`).
    Dimension,
    /// Interactive function-aware Pin-Swap Mode (`pin_swap`).
    PinSwap,
}

/// Most inner copper layers a stackup has: every layer but the two sides
/// of the largest stackup the rules allow.
const MAX_INNER: usize = sparksmith_core::MAX_COPPER_LAYERS - 2;

/// Which board layers Layout draws and picks. Hidden layers do not pick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layers {
    copper_top: bool,
    copper_bottom: bool,
    /// Inner copper layers 1 to [`MAX_INNER`].
    inner: [bool; MAX_INNER],
    /// Board vias (their rings and drills).
    vias: bool,
    silk_top: bool,
    silk_bottom: bool,
    courtyard: bool,
    /// The assembly drawing; hidden by default, since its outline and
    /// designator repeat the silkscreen's in the same place.
    assembly: bool,
    holes: bool,
}

impl Default for Layers {
    fn default() -> Self {
        Self {
            copper_top: true,
            copper_bottom: true,
            inner: [true; MAX_INNER],
            vias: true,
            silk_top: true,
            silk_bottom: true,
            courtyard: true,
            assembly: false,
            holes: true,
        }
    }
}

impl Layers {
    fn copper(&self, layer: Layer) -> bool {
        match layer {
            Layer::Top => self.copper_top,
            Layer::Bottom => self.copper_bottom,
        }
    }
    /// Whether a copper layer of the stackup shows.
    fn copper_layer(&self, layer: CopperLayer) -> bool {
        match layer {
            CopperLayer::Top => self.copper_top,
            CopperLayer::Bottom => self.copper_bottom,
            CopperLayer::Inner(n) => usize::from(n)
                .checked_sub(1)
                .and_then(|i| self.inner.get(i))
                .copied()
                .unwrap_or(true),
        }
    }
    /// The toggle of a copper layer, for the view popover; `None` for an
    /// inner layer no stackup can have.
    fn copper_layer_mut(&mut self, layer: CopperLayer) -> Option<&mut bool> {
        match layer {
            CopperLayer::Top => Some(&mut self.copper_top),
            CopperLayer::Bottom => Some(&mut self.copper_bottom),
            CopperLayer::Inner(n) => usize::from(n)
                .checked_sub(1)
                .and_then(|i| self.inner.get_mut(i)),
        }
    }
    /// A via shows with the via layer while a copper layer it joins does.
    fn via(&self, via: &Via, stack: &[CopperLayer]) -> bool {
        self.vias
            && stack
                .iter()
                .any(|l| self.copper_layer(*l) && via.on(*l, stack))
    }
    /// A through-hole pad shows while any copper layer does (inner
    /// flags of layers the stackup lacks are cleared by
    /// [`PcbEditor::seen`]); a bare hole with the hole layer.
    fn pad(&self, pad: &PlacedPad) -> bool {
        match pad.pad.kind {
            PadKind::PlatedThrough => {
                self.copper_top || self.copper_bottom || self.inner.iter().any(|v| *v)
            }
            PadKind::NonPlatedHole => self.holes,
            PadKind::Smd | PadKind::ExposedThermal | PadKind::Fiducial | PadKind::Mechanical => {
                self.copper(pad.layer)
            }
        }
    }
    fn drawing(&self, layer: BoardDrawing) -> bool {
        match layer {
            BoardDrawing::Silkscreen(Layer::Top) => self.silk_top,
            BoardDrawing::Silkscreen(Layer::Bottom) => self.silk_bottom,
            BoardDrawing::Courtyard(_) => self.courtyard,
            BoardDrawing::Assembly(_) => self.assembly,
        }
    }
}

/// The board side of a drawing layer.
fn drawing_side(layer: BoardDrawing) -> Layer {
    match layer {
        BoardDrawing::Silkscreen(side)
        | BoardDrawing::Courtyard(side)
        | BoardDrawing::Assembly(side) => side,
    }
}

/// One placed pad with its board outline and holes, cached per revision.
struct BoardPad {
    placed: PlacedPad,
    /// Its land on its own layer from the board plan
    /// ([`copper_paint::LayoutCopper`]); a bare hole's keep-out land.
    outline: CoreShape,
    holes: Vec<PlacedHole>,
}

/// The keep-out land of a pad without copper (a bare hole), which the board
/// plan has no body for. Never copper: Layout outlines it, unfilled.
fn bare_hole_land(placed: &PlacedPad) -> CoreShape {
    placed.outline()
}

impl BoardPad {
    fn contains(&self, p: Point) -> bool {
        self.outline.distance(p, true) <= 0.0
    }
}

/// Board millimetres to screen pixels, seen from above or (mirrored in x
/// about the board centre) from below.
#[derive(Clone, Copy)]
struct BoardView {
    view: View,
    flip: Option<Transform2>,
}

impl BoardView {
    fn new(view: View, board_width: f64, from_bottom: bool) -> Self {
        Self {
            view,
            // x → width − x: reflect across the x-axis, then turn 180°.
            flip: from_bottom.then_some(Transform2 {
                translate: [board_width, 0.0],
                rotation_deg: 180.0,
                mirror: true,
            }),
        }
    }
    fn seen(&self, p: Point) -> Point {
        self.flip.map_or(p, |f| f.apply(p))
    }
    fn screen(&self, p: Point) -> Pos2 {
        self.view.screen(self.seen(p))
    }
    /// The flip is its own inverse.
    fn world(&self, p: Pos2) -> Point {
        self.seen(self.view.world(p))
    }
    fn shape(&self, shape: &CoreShape, delta: Point) -> CoreShape {
        let moved = if delta == [0.0, 0.0] {
            shape.clone()
        } else {
            shape.translated(delta)
        };
        match self.flip {
            Some(f) => moved.transformed(&f),
            None => moved,
        }
    }
    fn text(&self, text: &PlacedText, delta: Point) -> PlacedText {
        let mut seen = text.clone();
        seen.at = [text.at[0] + delta[0], text.at[1] + delta[1]];
        if let Some(f) = self.flip {
            seen.at = f.apply(seen.at);
            seen.rotation_deg = f.apply_angle(text.rotation_deg).rem_euclid(360.0);
            seen.mirrored = !text.mirrored;
        }
        seen
    }
}

/// A card field whose commit can be refused; a refusal shows under it
/// (`refusal::Origin::Field`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Field {
    Position,
    Rotation,
    Side,
    TrackWidth,
    TrackLayer,
    TextOffset,
    TextPosition,
    BlockName,
    ViaPosition,
}

impl Field {
    const ALL: [Field; 9] = [
        Field::Position,
        Field::Rotation,
        Field::Side,
        Field::TrackWidth,
        Field::TrackLayer,
        Field::TextOffset,
        Field::TextPosition,
        Field::BlockName,
        Field::ViaPosition,
    ];
    fn id(self) -> egui::Id {
        egui::Id::unique(("pcb-field", self))
    }
}

/// Refused commits, by the field that sent them, in shown wording. They
/// are dropped when the subject or the document changes.
#[derive(Default)]
struct FieldErrors(std::collections::BTreeMap<Field, String>);

/// What the slot's Properties card inspects, for its scroll key and its
/// cached issue slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Inspected {
    Board,
    Hole(BoardFeatureId),
    Placement(Id),
    Unplaced(Id),
    Track(Id),
    Via(Id),
    Fill(Id),
    Keepout(Id),
    BoardText(Id),
    Block(Id),
    /// Two or more objects (`group`).
    Group,
    Review,
}

struct DragAirwires {
    key: (u64, Id, Point),
    connections: Vec<(WorldPad, WorldPad)>,
}

pub struct PcbEditor {
    /// What the operation returned this frame needs first: e.g. recording a
    /// newly picked enclosure [`FollowedFace`] (`AssemblyCommand::RecordReference`),
    /// defining a board parameter (`BoardCommand::AddParam`), or the blocks' part
    /// of a selection's Delete or Lock. `App::apply` applies all of `first` plus
    /// the returned operation in one atomic undo step, or none.
    pub(crate) first: Vec<Operation>,
    /// 3-state display mode for linked `.sc` mechanical enclosure shells in PCB 3D.
    enclosure_mode: crate::model_scene::MechanicalDisplayMode,
    /// Cached linked `.sc` enclosure meshes used for live mating-plug collision
    /// highlighting when `Mating Connectors & Plug Envelopes` is toggled ON.
    enclosure_mesh_cache: crate::scene::MechanicalDesignCache,
    /// Pending off-thread `layout.fanout` request queued by the Ribbon or palette.
    pending_fanout: Option<layout::autoroute::FanoutRequest>,
    /// Why the last Ribbon or palette tool did nothing, for a toast
    /// ([`Self::take_tool_refusal`]).
    tool_refused: Option<String>,
    /// Unroute with nothing selected waits for the person's confirmation
    /// before it rips up the whole board.
    unroute_confirm: bool,
    /// Pending off-thread `layout.tune_pairs` request queued by the Ribbon or palette.
    pending_tune_pairs: Option<layout::autoroute::tune::TunePairsRequest>,
    /// Mirrored 3D PDN heatmap display mode (synced from `App` for the Ribbon button).
    pdn_mode_mirror: crate::pdn_heatmap::PdnOverlayMode,
    /// Pending 3D PDN heatmap mode cycle requested from the Ribbon or palette.
    pending_pdn_cycle: bool,
    /// Two-finger scrolling across frames.
    trackpad: crate::navigation::Trackpad,
    mode: PcbMode,
    /// Synced mirror of `self.mode == PcbMode::ThreeD` for sibling modules.
    view_3d: bool,
    floorplan: plan_card::FloorplanUi,
    tool: Tool,
    instance: Option<Id>,
    /// Further parts a Locate selected with `instance` (both parts of a
    /// clearance issue); cleared by any other selection.
    also: Vec<Id>,
    track: Option<Id>,
    /// The inspected mounting hole in the board sketch.
    hole: Option<BoardFeatureId>,
    /// The selected board via.
    via: Option<Id>,
    net: Option<Id>,
    highlighted: Option<Id>,
    /// The net the Route tool highlighted, so ending the route turns off a
    /// highlight it made (and leaves one the user turned on).
    route_lit: Option<Id>,
    /// The copper layer Route draws on.
    layer: CopperLayer,
    /// The board's copper layers, top to bottom, per revision.
    stack: Vec<CopperLayer>,
    /// The Board card's Project row: the name last seen and the text being edited.
    project_name: (String, String),
    /// The Route tool's board point under the pointer while it hovers the
    /// canvas: where a layer key's via goes during a route.
    hover_at: Option<Point>,
    width: f64,
    /// The net and class width `width` was last set from, so a new net or
    /// a class edit sets the width and an edit by hand keeps it.
    width_from: Option<(Id, u64)>,
    route_start: Option<Point>,
    /// The Kelvin tie group and end waiting for the next electrical land click.
    anchor_pick: Option<crate::ties::AnchorPick>,
    tie_group: Option<sparksmith_core::TieId>,
    board_ties: crate::ties::BoardTies,
    /// A layer change pressed (V) during a route: the via's position and
    /// the layer the route reaches it on. The next click routes there,
    /// places the via and routes on on `layer` (`layout.route_layer_change`).
    pending_via: Option<(Point, CopperLayer)>,
    /// The route in progress besides its head, and the routing settings
    /// (`route_tool`).
    route: route_tool::RouteState,
    /// The tracks and vias the previewed route step shoves: drawn at their
    /// new places by the preview, not at their old ones.
    shoved: (Vec<Id>, Vec<Id>),
    /// Whether vias the Via tool and layer changes place are tented:
    /// the tool's own choice, else the rules' `tent vias` ([`Self::via_tented`]).
    via_tented: Option<bool>,
    /// What closes the holes of the vias the Via tool and layer changes
    /// place.
    via_fill: sparksmith_core::model::ViaFill,
    property_key: Option<((u64, u64), Option<Id>)>,
    position: Point,
    rotation: f64,
    placement_layer: Layer,
    update: crate::update_preview::UpdatePreview,
    zoom: f32,
    pan: Vec2,
    drag: Option<(Placement, Point)>,
    drag_position: Option<Point>,
    /// A via dragged with Select: the via, its place before, where the
    /// pointer took hold, and where it lands (on the grid).
    via_drag: Option<(Id, Point, Point, Point)>,
    /// The Via card's Position being edited.
    via_position: Point,
    /// A track dragged with Select (`track_drag`).
    track_drag: Option<track_drag::TrackDrag>,
    /// An interior trace corner dragged with Select (`track_drag`).
    corner_drag: Option<track_drag::CornerDrag>,
    /// A silkscreen designator dragged with Select (`legend_edit`).
    legend_drag: Option<legend_edit::LegendDrag>,
    drag_airwires: Option<DragAirwires>,
    show_airwires: bool,
    cached_revision: Option<u64>,
    /// The document the fields and drags belong to: its opening, and its
    /// revision without fill copper stored since (`Engine::content_revision`).
    cached_content: Option<(u64, u64)>,
    /// The engine's copper graph of the cached revision: the airwires and
    /// the drag preview read it.
    graph: Arc<CopperGraph>,
    airwires: Vec<(WorldPad, WorldPad)>,
    /// What the canvas and the Connections rows mark, projected from the
    /// window's one report of every issue ([`Self::reports`]) and kept
    /// until that report or the document changes. The checks never run on
    /// the UI thread for them.
    markers: Option<(crate::issue_reports::ViewKey, Markers)>,
    /// The board plan's copper, the only copper Layout draws, per revision.
    layout_copper: copper_paint::LayoutCopper,
    board_pads: Vec<BoardPad>,
    graphics: Vec<PlacedGraphic>,
    /// Both ends of every track with its net and layer, per revision, for
    /// snapping layer changes and vias to track ends.
    track_ends: Vec<(Point, Id, CopperLayer)>,
    /// Instances whose footprint draws an assembly or courtyard outline;
    /// the others get the package envelope as their outline.
    outlined: BTreeSet<Id>,
    /// Instances whose designator a placed text already shows.
    labelled: BTreeSet<Id>,
    /// Placed parts the active assembly variant does not fit, per
    /// revision: drawn crossed out.
    not_fitted: BTreeSet<Id>,
    /// Library updates & faulty-part advisories for the PCB Part Inspector.
    updates: Arc<Vec<sparksmith_core::catalog::UpdateAvailable>>,
    /// One-click `"Update project copy"` triggered from a PCB Part Inspector advisory.
    library_update: Option<(Id, crate::library_sources::FolderPick)>,
    layers: Layers,
    /// PCB 3D's layer toggles; its outer copper and silkscreen entries are
    /// `layers`' ([`PcbEditor::layer_view`]).
    view_layers: crate::layer_view::LayerView,
    /// The Board interface entry of the Layers menus, one setting for
    /// PCB 2D and 3D: the interface's datums drawn over the view at rest.
    /// Off by default; editing the interface shows them anyway
    /// ([`PcbEditor::paint_datums`]).
    interface_shown: bool,
    from_bottom: bool,
    /// The staged width of the selected track, committed on focus loss.
    track_width: f64,
    /// The field that had keyboard focus last frame, so Esc reverts it.
    editing: Option<Field>,
    /// The staged values last sent, so a refused commit is not resent
    /// every frame while the field still shows it.
    sent: std::collections::BTreeMap<Field, [f64; 2]>,
    /// The Designator section's Offset being edited.
    text_offset: Point,
    /// The Designator section's Board position being edited.
    text_position: Point,
    /// The Designator field that had keyboard focus last frame, so Esc reverts it.
    text_editing: Option<Field>,
    /// Esc this frame, for the Placement card's sections below its own.
    card_escape: bool,
    errors: FieldErrors,
    /// The Board Settings overview dialog while it is open.
    board_settings: Option<board_card::BoardSettings>,
    /// The Board setup dialog while it is open.
    setup: Option<board_card::BoardSetup>,
    /// Place 3D part…: the part-file chooser in Place mode.
    part_chooser: crate::part_chooser::PartChooser,
    /// The 3D part section of a selected mechanical part.
    part_section: part_place::PartSection,
    /// Off-thread generation & placement state for `pcb.place-fiducial`.
    fiducial_place: part_place::FiducialPlace,
    /// The revision before a 3D part was placed: the new part is selected
    /// once the engine is past it.
    select_placed: Option<u64>,
    /// The part just placed and the revision that placed it: moved clear
    /// of the parts there, joined to its placement, unless the document
    /// changed since (QA BUG-S3-11).
    clear_placed: Option<(Id, u64)>,
    /// Place component (`pcb.place`) was chosen: the app opens the Place
    /// palette over the board, once.
    place_request: bool,
    /// A just-created component was placed on the board at this revision:
    /// the app joins the placement to the create, once.
    place_join: Option<u64>,
    /// The board point at the centre of the Layout view, last drawn.
    view_centre: Option<Point>,
    /// The docked Stackup dialog (`stackup_panel`).
    stackup: Option<stackup_panel::StackupSetup>,
    /// The Design rules panel while it is open.
    rules: Option<rules_panel::RulesPanel>,
    /// The Production files dialog while it is open.
    production: Option<production::ProductionDialog>,
    /// The production folder kept for this project (the app's per-user
    /// settings); a new Production files dialog starts there.
    pub production_folder: Option<std::path::PathBuf>,
    /// A folder the dialog was just pointed at, for the app to keep.
    chosen_production_folder: Option<std::path::PathBuf>,
    /// The Production dialog asked to open the Firmware Pinmap Export modal.
    firmware_export_requested: bool,
    /// The board interface: its card, previews and drawn datums
    /// (`interface_card`).
    interface: interface_card::InterfaceUi,
    /// The project file, set by the app each frame: where the interface is
    /// published by default, and what relative linked design paths are read
    /// against. `None` for a project never saved.
    pub project_path: Option<std::path::PathBuf>,
    /// The file a project never saved was imported or restored from, set
    /// by the app each frame: an Untitled project's production files take
    /// its name, as its first save would.
    pub project_origin: Option<std::path::PathBuf>,
    /// Board bounds a Locate asked the next Layout frame to frame.
    frame_request: Option<[Point; 2]>,
    /// Bounds the next Layout frame shows whole, zooming out past the
    /// board's fit if need be (Update PCB's staged parts).
    overview_request: Option<[Point; 2]>,
    /// Instance whose schematic symbol the app should show next.
    show_in_schematic: Option<Id>,
    /// Every Connections row instead of the first eight.
    connections_all: bool,
    /// The Net classes card while it is open.
    net_classes: Option<net_classes::NetClassesCard>,
    /// The Assembly variants card while it is open.
    variants: Option<variants_card::VariantsCard>,
    /// The issue slot of the last inspected subject, per report of every
    /// area and document state.
    issue_slot: Option<(
        (crate::issue_reports::ViewKey, Inspected),
        Option<IssueSlot>,
    )>,
    /// The window's one report of every area, which the issue slot
    /// projects from ([`crate::issue_reports`]).
    reports: crate::issue_reports::SharedReports,
    /// The selected copper fill.
    fill: Option<Id>,
    /// The selected block.
    block: Option<Id>,
    /// The selected board keepout.
    keepout: Option<Id>,
    /// The keepout card's Name row: the keepout, its name last seen and
    /// the text being edited.
    keepout_name: (Option<Id>, String, String),
    /// The Keepout tool's settings.
    keepout_draw: keepout_tool::KeepoutDraw,
    /// The selected board text.
    board_text: Option<Id>,
    /// The Text tool's settings, and whether a click found no text to
    /// place.
    text_draw: text_tool::TextDraw,
    text_draw_needs_text: bool,
    /// The selected text's card while its fields are typed in.
    text_card: Option<text_tool::TextCard>,
    /// The blocks as they are drawn, and their card (`blocks`).
    blocks: blocks::Blocks,
    /// The fills' display copper, kept while their copper is unchanged.
    fill_meshes: fill_paint::FillCache,
    /// Fills whose copper is stale, per revision.
    stale_fills: BTreeSet<Id>,
    /// How Layout shows fill copper.
    fill_display: fill_paint::FillDisplay,
    /// How Layout shows the copper layers besides the active one.
    focus: LayerFocus,
    /// Board and footprint keepouts with flattened outlines, per revision.
    keepouts: Vec<layer_focus::KeepoutShape>,
    /// The Fill tool's outline in progress and settings.
    fill_draw: fill_tool::FillDraw,
    /// A handle of the selected fill's outline being dragged.
    fill_drag: Option<fill_tool::HandleDrag>,
    /// The Fill card's staged edit.
    fill_card: Option<fill_card::FillDraft>,
    /// The Placement card's Fill connection edit, and the pad it applies
    /// to (none: the whole part).
    pad_fill: Option<pad_fill_card::PadFillDraft>,
    pad_fill_target: Option<(Id, sparksmith_core::PadId)>,
    /// The Board shape mode (`board_shape_ui`).
    shape: board_shape_ui::ShapeMode,
    /// The Placement card's Board edge fields (`edge_card`).
    edge: edge_card::EdgeEdit,
    /// The High speed card while it is open (`signal_card`).
    signals: Option<signal_card::SignalCard>,
    /// The Tune tool's settings and preview (`tune_tool`).
    tune: tune_tool::TuneState,
    /// The right-click menu and what it is about (`menu`).
    menu: crate::context_menu::State<menu::Target>,
    /// A registry command a menu row asked the app to run.
    menu_command: Option<&'static str>,
    /// The selected part dimension, shared by Layout, 3D and the
    /// Properties card (its part is selected with it).
    dimension: Option<Id>,
    /// The Dimension tool and the drawn part dimensions of both views
    /// (`dimensions`).
    dims: dimensions::Dimensions,
    /// Two or more selected objects; empty for a single selection
    /// (`group`).
    group: group::Group,
    /// The group's parts being dragged.
    group_drag: Option<group::GroupDrag>,
    /// Where a selection rectangle was started, on screen.
    box_from: Option<Pos2>,
    /// Which kinds a click, the rectangle and ⌘A may select.
    filter: group::SelectFilter,
    /// The Parts and Vias band under the canvas.
    table: parts_table::PartsTable,
    /// The one cross-highlight slot the table, Layout and 3D share.
    hover: parts_table::Hover,
    /// PCB 3D's last hover ray: the pointer and what it hit.
    hover_3d_at: Option<hover_card::Hover3d>,
    /// What the thing under the pointer is (`about`).
    /// The last pad explicitly clicked/selected (`(instance, terminal)`), for `Shift+P`.
    selected_pad: Option<(Id, sparksmith_core::TerminalId)>,
    /// Pointer's board coordinate on the last hovered frame, for `Shift+P` fallback.
    hovered_board_at: Option<Point>,
    /// Live state while Interactive Pin-Swap Mode (`Tool::PinSwap`) is active.
    pin_swap: Option<pin_swap::PinSwapState>,
    /// Bound to the Autoroute "Allow pin-swap" checkbox (default checked).
    allow_pin_swap_autoroute: bool,
    hover_card: hover_card::HoverCard,
}

impl Default for PcbEditor {
    fn default() -> Self {
        Self {
            first: Vec::new(),
            enclosure_mode: crate::model_scene::MechanicalDisplayMode::XRay,
            enclosure_mesh_cache: crate::scene::MechanicalDesignCache::default(),
            pending_fanout: None,
            tool_refused: None,
            unroute_confirm: false,
            pending_tune_pairs: None,
            pdn_mode_mirror: crate::pdn_heatmap::PdnOverlayMode::Off,
            pending_pdn_cycle: false,
            trackpad: Default::default(),
            mode: PcbMode::Layout,
            view_3d: false,
            floorplan: Default::default(),
            tool: Tool::Select,
            instance: None,
            also: Vec::new(),
            track: None,
            hole: None,
            via: None,
            net: None,
            highlighted: None,
            route_lit: None,
            layer: CopperLayer::Top,
            hover_at: None,
            project_name: Default::default(),
            stack: vec![CopperLayer::Top, CopperLayer::Bottom],
            width: 0.3,
            width_from: None,
            route_start: None,
            anchor_pick: None,
            tie_group: None,
            board_ties: Default::default(),
            pending_via: None,
            route: Default::default(),
            shoved: Default::default(),
            via_tented: None,
            via_fill: Default::default(),
            property_key: None,
            position: [0.0; 2],
            rotation: 0.0,
            placement_layer: Layer::Top,
            update: Default::default(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            drag: None,
            drag_position: None,
            track_drag: None,
            corner_drag: None,
            legend_drag: None,
            via_drag: None,
            via_position: [0.0; 2],
            drag_airwires: None,
            show_airwires: true,
            cached_revision: None,
            cached_content: None,
            graph: Arc::default(),
            airwires: vec![],
            markers: None,
            layout_copper: Default::default(),
            board_pads: vec![],
            graphics: vec![],
            track_ends: vec![],
            outlined: BTreeSet::new(),
            labelled: BTreeSet::new(),
            not_fitted: BTreeSet::new(),
            updates: Arc::default(),
            library_update: None,
            layers: Layers::default(),
            view_layers: Default::default(),
            interface_shown: false,
            from_bottom: false,
            track_width: 0.0,
            editing: None,
            sent: Default::default(),
            text_offset: [0.0, 0.0],
            text_position: [0.0, 0.0],
            text_editing: None,
            card_escape: false,
            errors: FieldErrors::default(),
            board_settings: None,
            setup: None,
            part_chooser: Default::default(),
            part_section: Default::default(),
            fiducial_place: Default::default(),
            select_placed: None,
            clear_placed: None,
            place_request: false,
            place_join: None,
            view_centre: None,
            stackup: None,
            rules: None,
            production: None,
            production_folder: None,
            chosen_production_folder: None,
            firmware_export_requested: false,
            interface: Default::default(),
            project_path: None,
            project_origin: None,
            frame_request: None,
            overview_request: None,
            show_in_schematic: None,
            connections_all: false,
            net_classes: None,
            variants: None,
            issue_slot: None,
            reports: Default::default(),
            fill: None,
            block: None,
            keepout: None,
            keepout_name: Default::default(),
            keepout_draw: Default::default(),
            board_text: None,
            text_draw: Default::default(),
            text_draw_needs_text: false,
            text_card: None,
            blocks: Default::default(),
            fill_meshes: Default::default(),
            stale_fills: BTreeSet::new(),
            fill_display: Default::default(),
            focus: LayerFocus::All,
            keepouts: Vec::new(),
            fill_draw: Default::default(),
            fill_drag: None,
            fill_card: None,
            pad_fill: None,
            pad_fill_target: None,
            shape: Default::default(),
            edge: Default::default(),
            signals: None,
            tune: Default::default(),
            menu: Default::default(),
            menu_command: None,
            dimension: None,
            dims: Default::default(),
            group: Default::default(),
            group_drag: None,
            box_from: None,
            filter: Default::default(),
            table: Default::default(),
            hover: Default::default(),
            hover_3d_at: None,
            selected_pad: None,
            hovered_board_at: None,
            pin_swap: None,
            allow_pin_swap_autoroute: false,
            hover_card: hover_card::HoverCard::default(),
        }
    }
}

impl PcbEditor {
    /// Another document was opened: the editor starts anew on it. Only what
    /// is named here is kept: how the person views and draws, in any
    /// project. Everything else, a field added later too, is the old
    /// document's (its selection, dialogs, drafts, running jobs and paths)
    /// and goes with it.
    pub fn document_opened(&mut self) {
        let old = std::mem::take(self);
        *self = Self {
            trackpad: old.trackpad,
            mode: old.mode,
            view_3d: old.mode == PcbMode::ThreeD,
            floorplan: old.floorplan.kept(),
            show_airwires: old.show_airwires,
            layers: old.layers,
            view_layers: old.view_layers,
            interface_shown: old.interface_shown,
            from_bottom: old.from_bottom,
            fill_display: old.fill_display,
            focus: old.focus,
            filter: old.filter,
            allow_pin_swap_autoroute: old.allow_pin_swap_autoroute,
            blocks: old.blocks.kept(),
            route: route_tool::RouteState {
                posture: old.route.posture,
                mode: old.route.mode,
                vias_stay: old.route.vias_stay,
                ..Default::default()
            },
            // The window's one report follows the open document itself.
            reports: old.reports,
            ..Self::default()
        };
    }

    /// Take any pending off-thread `layout.fanout` request once.
    pub fn take_pending_fanout(&mut self) -> Option<layout::autoroute::FanoutRequest> {
        self.pending_fanout.take()
    }

    /// Why the last Ribbon or palette tool did nothing, once: the app
    /// shows it as a toast.
    pub fn take_tool_refusal(&mut self) -> Option<String> {
        self.tool_refused.take()
    }

    /// The parts Fanout works on: the selected parts, or the one selected
    /// part. Never a guess from the rest of the board.
    fn fanout_parts(&self, project: &Project) -> Vec<Id> {
        let mut instances: Vec<Id> = self.group.parts.iter().copied().collect();
        if instances.is_empty()
            && let Some(id) = self.instance
            && project.placements.iter().any(|p| p.instance == id)
        {
            instances.push(id);
        }
        instances
    }

    /// The nets of the selected tracks and vias, which Unroute rips up
    /// instead of the whole board.
    fn selected_copper_nets(&self, project: &Project) -> Vec<Id> {
        let tracks: BTreeSet<Id> = self
            .track
            .into_iter()
            .chain(self.group.tracks.iter().copied())
            .collect();
        let vias: BTreeSet<Id> = self
            .via
            .into_iter()
            .chain(self.group.vias.iter().copied())
            .collect();
        let nets: BTreeSet<Id> = project
            .tracks
            .iter()
            .filter(|t| tracks.contains(&t.id))
            .map(|t| t.net)
            .chain(
                project
                    .vias
                    .iter()
                    .filter(|v| vias.contains(&v.id))
                    .map(|v| v.net),
            )
            .collect();
        nets.into_iter().collect()
    }

    /// Unroute: the nets of the selected copper in one undo step, else
    /// (nothing of it selected) the whole board once the person confirms.
    fn unroute(&mut self, project: &Project) -> Option<Operation> {
        let nets = self.selected_copper_nets(project);
        if nets.is_empty() {
            if project.tracks.iter().any(|t| !t.locked) || project.vias.iter().any(|v| !v.locked) {
                self.unroute_confirm = true;
            } else {
                self.tool_refused = Some("Nothing to unroute: no unlocked tracks or vias".into());
            }
            return None;
        }
        let request = layout::autoroute::UnrouteRequest {
            nets,
            ..Default::default()
        };
        match layout::autoroute::unroute::plan(project, &request) {
            Ok((objects, _)) if !objects.tracks.is_empty() || !objects.vias.is_empty() => {
                Some(Operation::Layout(LayoutCommand::DeleteObjects { objects }))
            }
            Ok(_) => {
                self.tool_refused =
                    Some("Can't unroute: the selected copper's nets are locked".to_owned());
                None
            }
            Err(error) => {
                self.tool_refused = Some(format!(
                    "Can't unroute: {}",
                    crate::refusal::shown_error(&error)
                ));
                None
            }
        }
    }

    /// Every unlocked track and via on the board, as one undo step.
    fn unroute_board(project: &Project) -> Option<Operation> {
        let request = layout::autoroute::UnrouteRequest {
            all: true,
            ..Default::default()
        };
        let (objects, _) = layout::autoroute::unroute::plan(project, &request).ok()?;
        (!objects.tracks.is_empty() || !objects.vias.is_empty())
            .then_some(Operation::Layout(LayoutCommand::DeleteObjects { objects }))
    }

    /// The whole-board Unroute's answer: Unroute rips up the board, Cancel
    /// nothing.
    pub(super) fn answer_unroute(&mut self, proceed: bool, project: &Project) -> Option<Operation> {
        if !std::mem::take(&mut self.unroute_confirm) || !proceed {
            return None;
        }
        Self::unroute_board(project)
    }

    /// The whole-board Unroute's confirmation while it waits.
    fn unroute_confirmation(
        &mut self,
        ctx: &egui::Context,
        project: &Project,
    ) -> Option<Operation> {
        if !self.unroute_confirm {
            return None;
        }
        let tracks = project.tracks.iter().filter(|t| !t.locked).count();
        let vias = project.vias.iter().filter(|v| !v.locked).count();
        let text = format!(
            "Remove {} and {} from the whole board? Locked copper stays. \
             Select tracks or vias first to unroute only their nets.",
            kit::counted(tracks, "unlocked track", "unlocked tracks"),
            kit::counted(vias, "via", "vias"),
        );
        let answer = kit::dialog::confirm(
            ctx,
            egui::Id::unique("pcb-unroute-board"),
            "Unroute board",
            &text,
            "Unroute",
        )?;
        self.answer_unroute(answer, project)
    }

    /// Take any pending off-thread `layout.tune_pairs` request once.
    pub fn take_pending_tune_pairs(&mut self) -> Option<layout::autoroute::tune::TunePairsRequest> {
        self.pending_tune_pairs.take()
    }

    /// Keep the Ribbon's 3D PDN Heatmap button state in sync with `App`.
    pub fn set_pdn_mode_mirror(&mut self, mode: crate::pdn_heatmap::PdnOverlayMode) {
        self.pdn_mode_mirror = mode;
    }

    /// Take any pending 3D PDN Heatmap cycle request once.
    pub fn take_pending_pdn_cycle(&mut self) -> bool {
        std::mem::take(&mut self.pending_pdn_cycle)
    }

    /// The layers PCB 3D shows: its own toggles, with the outer copper and
    /// silkscreen toggles it shares with PCB 2D.
    pub fn layer_view(&self) -> crate::layer_view::LayerView {
        let mut view = self.view_layers.clone();
        for (layer, visible) in self.shared_layers() {
            view.set(layer, visible);
        }
        view
    }

    /// Set the layers PCB 3D shows; the shared toggles change in 2D too.
    pub fn set_layer_view(&mut self, view: crate::layer_view::LayerView) {
        use crate::layer_view::ViewLayer;
        for (layer, _) in self.shared_layers() {
            let visible = view.visible(layer);
            let l = &mut self.layers;
            let flag = match layer {
                ViewLayer::Copper(copper) => l.copper_layer_mut(copper),
                ViewLayer::Silkscreen(Layer::Top) => Some(&mut l.silk_top),
                ViewLayer::Silkscreen(Layer::Bottom) => Some(&mut l.silk_bottom),
                ViewLayer::Vias => Some(&mut l.vias),
                _ => None,
            };
            if let Some(flag) = flag {
                *flag = visible;
            }
        }
        self.view_layers = view;
    }

    /// Whether the Board interface entry (PCB 2D and 3D) is on.
    pub fn shows_interface(&self) -> bool {
        self.interface_shown
    }

    /// Turn the Board interface entry on or off in PCB 2D and 3D: display
    /// only, the model is neither rebuilt nor packed again.
    pub fn set_shows_interface(&mut self, shown: bool) {
        self.interface_shown = shown;
    }

    /// The toggles PCB 2D and 3D share: every copper layer, the vias and
    /// both silkscreens.
    fn shared_layers(&self) -> Vec<(crate::layer_view::ViewLayer, bool)> {
        use crate::layer_view::ViewLayer;
        let l = &self.layers;
        let inner = (1..=MAX_INNER).filter_map(|n| u8::try_from(n).ok());
        [CopperLayer::Top, CopperLayer::Bottom]
            .into_iter()
            .chain(inner.map(CopperLayer::Inner))
            .map(|c| (ViewLayer::Copper(c), l.copper_layer(c)))
            .chain([
                (ViewLayer::Vias, l.vias),
                (ViewLayer::Silkscreen(Layer::Top), l.silk_top),
                (ViewLayer::Silkscreen(Layer::Bottom), l.silk_bottom),
            ])
            .collect()
    }

    pub fn mode(&self) -> PcbMode {
        self.mode
    }
    /// Switch between Layout, Floorplan and 3D views. Selection and undo
    /// history are shared; leaving Layout ends Layout-only 2D tools.
    pub fn set_mode(&mut self, mode: PcbMode) {
        self.mode = mode;
        self.view_3d = mode == PcbMode::ThreeD;
        self.reset_route();
        if mode != PcbMode::Layout && self.tool != Tool::Dimension {
            self.end_route();
        }
        if mode == PcbMode::Floorplan {
            self.shape.active = false;
        }
        self.dims.view_switched();
        self.cancel_drag();
        self.cancel_floorplan_drag();
    }
    pub fn is_floorplan(&self) -> bool {
        self.mode == PcbMode::Floorplan
    }
    pub fn is_3d(&self) -> bool {
        self.mode == PcbMode::ThreeD
    }

    pub fn enclosure_mode(&self) -> crate::model_scene::MechanicalDisplayMode {
        self.enclosure_mode
    }

    pub fn set_enclosure_mode(&mut self, mode: crate::model_scene::MechanicalDisplayMode) {
        self.enclosure_mode = mode;
    }

    pub fn cycle_enclosure_mode(&mut self) -> crate::model_scene::MechanicalDisplayMode {
        self.enclosure_mode = self.enclosure_mode.next();
        self.enclosure_mode
    }

    /// Build the active single-board PCB 3D linked `.sc` enclosure overlay
    /// configuration for `project`, resolving relative hints against the open
    /// project path.
    pub fn enclosure_config(&self, project: &Project) -> crate::scene::ProjectEnclosureConfig {
        if project.assembly_links.is_empty() {
            return crate::scene::ProjectEnclosureConfig {
                mode: crate::model_scene::MechanicalDisplayMode::Hidden,
                links: Vec::new(),
            };
        }
        let base = self
            .project_path
            .as_deref()
            .or(self.project_origin.as_deref());
        let links = project
            .assembly_links
            .iter()
            .map(|link| crate::scene::ProjectEnclosureLink {
                link_id: link.id,
                label: link.label.clone(),
                sc_path: interface_card::resolved(base, &link.assembly_hint),
                design_path: interface_card::resolved(base, &link.design_hint),
                default_opacity_milli: 350,
            })
            .collect();
        crate::scene::ProjectEnclosureConfig {
            mode: self.enclosure_mode,
            links,
        }
    }

    /// Return `(link_id, display_hint)` for any linked `.sc` enclosure whose
    /// resolved file does not exist on disk, so PCB 3D can surface an explicit
    /// warning banner instead of failing silently.
    pub fn missing_enclosure_links(
        &self,
        project: &Project,
    ) -> Vec<(
        sparksmith_core::model::assembly_link::AssemblyLinkId,
        String,
    )> {
        if project.assembly_links.is_empty() {
            return Vec::new();
        }
        let base = self
            .project_path
            .as_deref()
            .or(self.project_origin.as_deref());
        project
            .assembly_links
            .iter()
            .filter_map(|link| {
                let resolved = interface_card::resolved(base, &link.assembly_hint);
                (!resolved.exists()).then(|| (link.id, link.assembly_hint.clone()))
            })
            .collect()
    }

    /// Build the display-only 3D visibility overlay for single-board PCB 3D
    /// (`Mating Connectors & Plug Envelopes`, `Port Gizmos`, `Keepouts`).
    /// Returns `None` when none of those overlay toggles are active (zero cost,
    /// zero mesh rebuilds).
    pub fn build_pcb_3d_overlay(
        &mut self,
        project: &Project,
    ) -> Option<crate::pcb_renderer::AssemblyOverlay> {
        let vis = self.layer_view().scene_visibility();
        if !vis.mating_plug_envelopes && !vis.port_gizmos && !vis.keepouts {
            return None;
        }
        use crate::pcb_renderer::{
            AssemblyOverlay, KeepoutOverlay, MatingPlugOverlay, PortGizmo, PortGizmoStatus,
        };
        use sparksmith_assembly::{
            Aabb3, FLUSH_TOL_MM, MatingPlugEnvelope, PreparedSolidMesh,
            derive_mating_plug_envelope, is_external_mating_port,
        };
        use sparksmith_core::interface::package::all_board_ports;

        let mut overlay = AssemblyOverlay::default();
        let ports = all_board_ports(project);

        // If Mating Plug Envelopes are shown and the board has linked .sc
        // enclosures, prepare solid meshes from the warm cache for red
        // interference highlighting (zero repeated disk parsing).
        let prepared_mechs: Vec<PreparedSolidMesh> =
            if vis.mating_plug_envelopes && !project.assembly_links.is_empty() {
                let cfg = self.enclosure_config(project);
                let mut out = Vec::new();
                for link in &cfg.links {
                    if let Ok(loaded) = self
                        .enclosure_mesh_cache
                        .load(&link.sc_path, Some(&link.design_path))
                    {
                        for solid in loaded.to_assembly_solid_meshes(
                            &link.label,
                            &sparksmith_core::geometry::Transform3::IDENTITY,
                        ) {
                            let prep = PreparedSolidMesh::build(&solid);
                            if prep.triangle_count() > 0 {
                                out.push(prep);
                            }
                        }
                    }
                }
                out
            } else {
                Vec::new()
            };

        for placed in &ports {
            if vis.port_gizmos {
                overlay.ports.push(PortGizmo {
                    label: placed.name.clone(),
                    origin_mm: placed.origin_mm.map(|v| v as f32),
                    mating_axis: placed.mating_axis.map(|v| v as f32),
                    index_axis: placed.index_axis.map(|v| v as f32),
                    radius_mm: 2.2,
                    status: PortGizmoStatus::Neutral,
                });
            }
            if vis.keepouts
                && let Some(ko) = placed.keepout
            {
                let hx = ko.aperture_mm[0] * 0.5;
                let hy = ko.aperture_mm[1] * 0.5;
                if hx > 0.05 && hy > 0.05 && ko.reach_mm > 0.3 {
                    let env = MatingPlugEnvelope {
                        family_label: String::new(),
                        local_box: Aabb3 {
                            min: [-hx, -hy, 0.25],
                            max: [hx, hy, ko.reach_mm],
                        },
                        width_mm: ko.aperture_mm[0],
                        height_mm: ko.aperture_mm[1],
                        reach_mm: ko.reach_mm,
                    };
                    let corners = env.world_corners(
                        placed.origin_mm,
                        placed.index_axis,
                        placed.normal_axis,
                        placed.mating_axis,
                    );
                    overlay.keepouts.push(KeepoutOverlay {
                        corners_mm: corners.map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]),
                    });
                }
            }
            if vis.mating_plug_envelopes
                && is_external_mating_port(placed.external, &placed.interface)
                && let Some(plug) =
                    derive_mating_plug_envelope(&placed.interface, placed.keepout, &placed.name)
            {
                let colliding = prepared_mechs.iter().any(|mesh| {
                    mesh.intersect_oriented_box(
                        placed.origin_mm,
                        placed.index_axis,
                        placed.normal_axis,
                        placed.mating_axis,
                        &plug.local_box,
                        FLUSH_TOL_MM,
                    )
                    .is_some()
                });
                let corners = plug.world_corners(
                    placed.origin_mm,
                    placed.index_axis,
                    placed.normal_axis,
                    placed.mating_axis,
                );
                let sweep_to = [
                    (placed.origin_mm[0] + placed.mating_axis[0] * plug.reach_mm) as f32,
                    (placed.origin_mm[1] + placed.mating_axis[1] * plug.reach_mm) as f32,
                    (placed.origin_mm[2] + placed.mating_axis[2] * plug.reach_mm) as f32,
                ];
                overlay.mating_plugs.push(MatingPlugOverlay {
                    label: format!("{} ({})", placed.name, plug.family_label),
                    corners_mm: corners.map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]),
                    sweep_from_mm: placed.origin_mm.map(|v| v as f32),
                    sweep_to_mm: sweep_to,
                    colliding,
                });
            }
        }
        (!overlay.is_empty()).then_some(overlay)
    }
    /// Switch between Layout and 3D. 3D has no 2D tools: an armed Route
    /// ends, so no 2D tool card shows there; selection is kept. The
    /// Dimension tool is both views': it stays on with its picks.
    pub fn set_3d(&mut self, enabled: bool) {
        self.set_mode(if enabled {
            PcbMode::ThreeD
        } else {
            PcbMode::Layout
        });
    }
    pub fn selected_instance(&self) -> Option<Id> {
        self.instance
    }
    pub fn selected_hole(&self) -> Option<BoardFeatureId> {
        self.hole
    }
    pub fn selected_track(&self) -> Option<Id> {
        self.track
    }
    fn tie_selected(&self, instance: Id, group: sparksmith_core::TieId) -> bool {
        self.is_selected(instance)
            && (self.instance != Some(instance) || self.tie_group.is_none_or(|g| g == group))
    }
    fn net_is_highlighted(&self, net: Id) -> bool {
        self.highlighted == Some(net)
            || self
                .board_ties
                .net_groups(net)
                .iter()
                .any(|&(i, g)| self.tie_selected(i, g))
    }
    pub fn tie_focus(&self) -> crate::ties::Focus {
        let nets = self
            .board_ties
            .rows()
            .iter()
            .filter(|r| self.tie_selected(r.tie.instance, r.tie.group))
            .flat_map(|r| r.tie.ends.values().flatten().copied())
            .collect();
        self.board_ties
            .focus(self.instance.zip(self.tie_group), nets)
    }
    pub fn highlighted_net(&self) -> Option<Id> {
        self.highlighted
    }
    pub fn set_selection(&mut self, instance: Option<Id>, track: Option<Id>, net: Option<Id>) {
        self.anchor_pick = None;
        self.tie_group = None;
        self.net = net;
        self.highlighted = net;
        if instance != self.instance {
            self.connections_all = false;
        }
        self.instance = instance;
        self.also.clear();
        self.group = Group::default();
        // A dimension is selected with its part (`select_dimension`).
        self.dimension = None;
        self.track = track;
        self.hole = None;
        self.via = None;
        self.fill = None;
        self.block = None;
        self.keepout = None;
        self.board_text = None;
        self.text_card = None;
        self.fill_drag = None;
        self.discard_staged();
    }

    /// Select a board via and light its net, as a 2D or 3D pick does.
    pub fn select_via(&mut self, via: Id, net: Option<Id>) {
        self.set_selection(None, None, net);
        self.via = Some(via);
    }

    /// Leave the Route tool for Select: the route in progress ends and the
    /// net highlight the route made goes with it.
    fn end_route(&mut self) {
        self.tool = Tool::Select;
        self.pin_swap = None;
        self.reset_route();
        self.route.ended = false;
        self.fill_draw.clear();
        if let Some(net) = self.route_lit.take()
            && self.highlighted == Some(net)
        {
            self.highlighted = None;
        }
    }

    /// The Route tool lights `net`; [`Self::end_route`] turns it off.
    fn route_highlight(&mut self, net: Option<Id>) {
        if self.highlighted != net {
            self.route_lit = net;
        }
        self.highlighted = net;
    }

    /// Whether a Locate asked the next frame to frame something.
    #[cfg(test)]
    pub fn has_frame_request(&self) -> bool {
        self.frame_request.is_some()
    }

    /// Whether `id` is selected, inspected or located with the inspected.
    #[cfg(test)]
    pub fn is_located(&self, id: Id) -> bool {
        self.is_selected(id)
    }

    /// Whether `id` is selected: the inspected part or one located with it.
    fn is_selected(&self, id: Id) -> bool {
        self.instance == Some(id) || self.also.contains(&id) || self.group.parts.contains(&id)
    }

    /// Drop uncommitted field edits and their refusals; the next sync
    /// reloads the fields from the document. Called on every tool or
    /// subject change.
    fn discard_staged(&mut self) {
        self.property_key = None;
        self.editing = None;
        self.sent.clear();
        self.errors.0.clear();
    }

    /// The instance whose symbol the Schematic workspace should select
    /// ("Schematic ›" in the placement footer), once.
    pub fn take_show_in_schematic(&mut self) -> Option<Id> {
        self.show_in_schematic.take()
    }

    fn sync(&mut self, engine: &Engine) {
        // A route step the engine took continues the route; any other
        // change ends it.
        let revision = engine.revision();
        let continued = self.settle_route(engine.project(), revision)
            || self
                .cached_revision
                .is_some_and(|cached| self.route_revision(cached, revision) == cached);
        self.route
            .fill_stores
            .retain(|(_, after)| *after > revision);
        // Fill copper stored in the background changes nothing the person
        // holds: a drag, an outline being drawn or a typed value goes on.
        let content = (engine.opening(), engine.content_revision());
        let edited = self.cached_content != Some(content);
        self.cached_content = Some(content);
        if self.cached_revision != Some(revision) {
            if edited {
                self.cancel_drag();
                self.fill_drag = None;
                self.fill_draw.clear();
            }
            if !continued {
                self.reset_route();
            }
            if self
                .hole
                .is_some_and(|id| !engine.project().board().holes.iter().any(|h| h.id == id))
            {
                self.hole = None;
            }
            // A copper tool still armed when its board lost its profile
            // (undo took it back) ends: it would draw at no width.
            if engine.project().rules.profile.is_none()
                && matches!(
                    self.tool,
                    Tool::Route | Tool::Via | Tool::Fill | Tool::Keepout | Tool::Tune
                )
            {
                self.end_route();
            }
            if edited && self.tool == Tool::PinSwap {
                self.exit_pin_swap();
            }
            self.stack = engine.project().stackup.layers();
            if !self.stack.contains(&self.layer) {
                self.layer = CopperLayer::Top;
            }
            if self
                .via
                .is_some_and(|id| !engine.project().vias.iter().any(|v| v.id == id))
            {
                self.via = None;
            }
            {
                // The plan reads the host's materials, as the 3D view does.
                let _context = engine.enter_context();
                self.layout_copper.update(engine.project());
            }
            self.fill_meshes
                .update(engine.project(), &self.layout_copper);
            self.stale_fills = layout::fill::status(engine.project())
                .into_iter()
                .filter(|s| s.stale)
                .map(|s| s.fill)
                .collect();
            if self
                .fill
                .is_some_and(|id| engine.project().fill(id).is_none())
            {
                self.fill = None;
            }
            if self
                .block
                .is_some_and(|id| engine.project().block(id).is_none())
            {
                self.block = None;
            }
            if self
                .keepout
                .is_some_and(|id| engine.project().keepout(id).is_none())
            {
                self.keepout = None;
            }
            if self
                .board_text
                .is_some_and(|id| engine.project().board_text(id).is_none())
            {
                self.board_text = None;
            }
            self.graph = engine.copper_graph();
            self.airwires = self.graph.airwires();
            self.board_ties = Default::default();
            self.cache_board(engine.project());
            self.cached_revision = Some(engine.revision());
            // An instance without a placement stays selected: the card
            // shows it as not placed.
            if self
                .instance
                .is_some_and(|id| engine.project().instance(id).is_none())
            {
                self.instance = None;
            }
            if self
                .track
                .is_some_and(|id| !engine.project().tracks.iter().any(|t| t.id == id))
            {
                self.track = None;
            }
            self.prune_group(engine.project());
            if self
                .net
                .is_some_and(|id| engine.project().net(id).is_none())
            {
                self.net = None;
                self.highlighted = None;
                self.reset_route();
            }
        }
        self.project_markers(engine);
        if let Some(rows) = self.reports.ties(engine) {
            self.board_ties.update(
                rows,
                self.board_pads
                    .iter()
                    .filter_map(|p| Some((p.placed.terminal?, p.placed.pad.id))),
            );
        }
        let key = (
            content,
            self.instance
                .or(self.track)
                .or(self.via)
                .or(self.fill)
                .or(self.block),
        );
        if self.property_key != Some(key) {
            // A new revision or subject: the fields show the document again.
            self.sent.clear();
            self.errors.0.clear();
            if let Some(track) = engine
                .project()
                .tracks
                .iter()
                .find(|t| Some(t.id) == self.track)
            {
                self.track_width = track.width_mm();
            }
            if let Some(via) = self.via.and_then(|id| engine.project().via(id)) {
                self.via_position = via.position_mm();
            }
            if let Some(p) = engine
                .project()
                .placements
                .iter()
                .find(|p| Some(p.instance) == self.instance)
            {
                self.position = p.position_mm();
                self.rotation = p.rotation_deg();
                self.placement_layer = p.layer;
                self.text_offset = engine
                    .project()
                    .instance(p.instance)
                    .and_then(|instance| {
                        let text = target_text(engine.project(), p.instance)?;
                        instance
                            .text_placements
                            .get(&text)
                            .map(|t| t.offset.to_mm_f64())
                    })
                    .unwrap_or_default();
                self.text_position =
                    Self::designator_board_position(engine.project(), p.instance, self.text_offset)
                        .unwrap_or_else(|| p.position_mm());
                self.text_editing = None;
            }
            self.property_key = Some(key);
        }
        self.select_added_dimension(engine.project());
        self.sync_shape(engine);
    }

    /// The copper graph of `project` at `revision`: the engine's, which the
    /// editor holds for its cached revision, else built for it.
    pub(super) fn revision_graph(&self, project: &Project, revision: u64) -> Arc<CopperGraph> {
        match self.cached_revision {
            Some(r) if r == revision => Arc::clone(&self.graph),
            _ => Arc::new(CopperGraph::of(project)),
        }
    }

    /// Place pads and graphics once per revision.
    fn cache_board(&mut self, project: &Project) {
        let copper = &self.layout_copper;
        self.board_pads = layout::placed_pads(project)
            .into_iter()
            .map(|placed| {
                // The land on the pad's own layer, as the plan has it; a
                // bare hole has no copper, only its keep-out land.
                let land = copper
                    .land(placed.instance, placed.pad.id, placed.layer.into())
                    .or_else(|| {
                        copper
                            .lands(placed.instance, placed.pad.id)
                            .first()
                            .map(|(_, shape)| shape)
                    })
                    .cloned();
                BoardPad {
                    outline: land.unwrap_or_else(|| bare_hole_land(&placed)),
                    holes: placed.holes(),
                    placed,
                }
            })
            .collect();
        self.graphics = layout::placed_graphics(project);
        self.blocks.cache(project);
        self.keepouts = layer_focus::keepout_shapes(project);
        self.track_ends = project
            .tracks
            .iter()
            .flat_map(|t| [(t.start_mm(), t.net, t.layer), (t.end_mm(), t.net, t.layer)])
            .collect();
        self.outlined = self
            .graphics
            .iter()
            .filter(|g| {
                matches!(
                    g.layer,
                    BoardDrawing::Assembly(_) | BoardDrawing::Courtyard(_)
                )
            })
            .filter_map(PlacedGraphic::instance)
            .collect();
        self.labelled = self
            .graphics
            .iter()
            .filter(|g| {
                matches!(&g.item, PlacedItem::Text(text) if g.instance()
                    .and_then(|id| project.instance(id))
                    .is_some_and(|i| !i.designator.is_empty() && text.text == i.designator))
            })
            .filter_map(PlacedGraphic::instance)
            .chain(project.placements.iter().filter_map(|p| {
                let text = target_text(project, p.instance)?;
                project
                    .instance(p.instance)?
                    .text_placements
                    .get(&text)
                    .is_some_and(|t| t.hidden)
                    .then_some(p.instance)
            }))
            .collect();
        // What the active variant leaves off (`variants::fitted`'s
        // population): its copper stays, its outline is crossed out.
        let active = project.variants.active();
        self.not_fitted = project
            .placements
            .iter()
            .filter(|p| {
                project.instance(p.instance).is_some_and(|i| {
                    !sparksmith_core::instances::variants::population(i, active).is_populated()
                })
            })
            .map(|p| p.instance)
            .collect();
    }

    fn cancel_drag(&mut self) {
        self.drag = None;
        self.group_drag = None;
        self.via_drag = None;
        self.box_from = None;
        self.track_drag = None;
        self.corner_drag = None;
        self.legend_drag = None;
        self.drag_position = None;
        self.drag_airwires = None;
    }

    /// Recompute only when the snapped position changes. The revision's
    /// copper graph, with only the dragged part's pads joined again at
    /// their moved outlines, detects newly detached routed pads as well as
    /// moving existing airwire endpoints.
    /// The preview never enters Engine history, and is discarded on release
    /// or Escape.
    fn refresh_drag_airwires(&mut self, engine: &Engine) {
        let (Some((placement, _)), Some(position)) = (&self.drag, self.drag_position) else {
            self.drag_airwires = None;
            return;
        };
        if self.cached_revision != Some(engine.revision()) {
            // The copper belongs to another revision; sync cancels the drag.
            self.drag_airwires = None;
            return;
        }
        let key = (engine.revision(), placement.instance, position);
        if self
            .drag_airwires
            .as_ref()
            .is_some_and(|preview| preview.key == key)
        {
            return;
        }
        let p = placement.position_mm();
        let delta = [position[0] - p[0], position[1] - p[1]];
        self.drag_airwires = Some(DragAirwires {
            key,
            connections: self.graph.carried_airwires(placement.instance, delta),
        });
    }

    fn visible_airwires(&self) -> &[(WorldPad, WorldPad)] {
        self.drag_airwires
            .as_ref()
            .map(|preview| preview.connections.as_slice())
            .unwrap_or(&self.airwires)
    }

    /// Tabs are Layout, Floorplan and 3D views of one board, with shared
    /// selection and undo; groups are commands.
    pub fn ribbon(&mut self, engine: &Engine) -> crate::shell::Ribbon {
        use crate::shell::{Group, Ribbon, Tab, Tool as Button};
        self.sync(engine);
        let reviewing = self.update.is_open();
        let not_layout = self.mode != PcbMode::Layout;
        let tabs = vec![
            Tab {
                id: "layout",
                label: "Layout",
                active: self.mode == PcbMode::Layout,
            },
            Tab {
                id: "floorplan",
                label: "Floorplan",
                active: self.mode == PcbMode::Floorplan,
            },
            Tab {
                id: "3d",
                label: "3D",
                active: self.mode == PcbMode::ThreeD,
            },
        ];
        if reviewing {
            return Ribbon {
                tabs,
                groups: vec![],
                notice: Some("Review the update in Properties"),
            };
        }
        if self.shape.active && self.mode == PcbMode::Layout {
            return Ribbon {
                tabs,
                groups: self.shape_groups(),
                notice: None,
            };
        }
        let pending = !layout::sync_preview(engine.project()).is_empty();
        let project = engine.project();
        let has_pairs_or_groups =
            !project.rules.diff_pairs.is_empty() || !project.rules.length_groups.is_empty();
        let has_unlocked_copper =
            project.tracks.iter().any(|t| !t.locked) || project.vias.iter().any(|v| !v.locked);
        Ribbon {
            tabs,
            groups: vec![
                Group {
                    label: "Schematic",
                    tools: vec![
                        Button::new("update", "component", "Update PCB")
                            .enabled(pending)
                            .tip("Preview bringing schematic changes to the board"),
                    ],
                },
                Group {
                    label: "Edit",
                    tools: if self.is_3d() {
                        // Declutter 3D workspace ribbon: show only 3D-applicable tools
                        // instead of a row of disabled 2D layout tools.
                        vec![
                            Button::new("select", "move", "Select")
                                .selected(self.tool == Tool::Select)
                                .tip("Select and inspect parts in 3D"),
                            Button::new("dimension", "dimension", "Dimension")
                                .selected(self.tool == Tool::Dimension)
                                .tip("Dimension a part to a face, edge, hole or board edge"),
                            Button::new("place-part", "component", "3D part")
                                .selected(self.part_chooser.is_open())
                                .tip("Place a parametric 3D part (nut, spacer, heatsink) from a part file"),
                        ]
                    } else {
                        vec![
                            Button::new("select", "move", "Select")
                                .selected(self.tool == Tool::Select)
                                .tip("Select and move placements"),
                            Button::new("route", "trace", "Route")
                                .enabled(!not_layout)
                                .selected(self.tool == Tool::Route)
                                .tip(if not_layout {
                                    "Route copper from a pad; switch to Layout to route"
                                } else {
                                    "Route copper from a pad"
                                }),
                            Button::family(
                                Button::new("autoroute", "trace", "Autoroute")
                                    .enabled(!self.is_3d() && !project.placements.is_empty())
                                    .tip(if self.is_3d() {
                                        "Autoroute all open connections on the board; switch to Layout to autoroute"
                                    } else {
                                        "Autoroute all open connections on the board; one undo step"
                                    }),
                                vec![
                                    Button::new("autoroute", "trace", "Autoroute")
                                        .enabled(!self.is_3d() && !project.placements.is_empty())
                                        .tip(if self.is_3d() {
                                            "Autoroute all open connections on the board; switch to Layout to autoroute"
                                        } else {
                                            "Autoroute all open connections on the board; one undo step"
                                        }),
                                    Button::new("fanout", "trace", "Fanout")
                                        .enabled(!not_layout && !project.placements.is_empty())
                                        .tip(if not_layout {
                                            "Escape BGA and fine-pitch SMD pads to planes; switch to Layout to run fanout"
                                        } else if project.placements.is_empty() {
                                            "Place components on the board before running fanout"
                                        } else {
                                            "Escape the selected BGA or fine-pitch part's pads to planes off-thread; one undo step"
                                        }),
                                    Button::new("tune-pairs", "dimension", "Tune pairs")
                                        .enabled(
                                            !not_layout
                                                && !project.tracks.is_empty()
                                                && has_pairs_or_groups,
                                        )
                                        .tip(if not_layout {
                                            "Match differential-pair skew and length groups; switch to Layout first"
                                        } else if !has_pairs_or_groups {
                                            "Define a differential pair or length group in High speed rules first"
                                        } else if project.tracks.is_empty() {
                                            "Route differential-pair tracks before tuning pairs"
                                        } else {
                                            "Automatically match differential-pair skew and length groups off-thread; one undo step"
                                        }),
                                    Button::new("unroute-board", "close", "Unroute")
                                        .enabled(!not_layout && has_unlocked_copper)
                                        .tip(if not_layout {
                                            "Rip up the selected tracks' nets, or the whole board; switch to Layout first"
                                        } else if !has_unlocked_copper {
                                            "No unlocked tracks or vias to unroute"
                                        } else {
                                            "Rip up the unlocked copper of the selected tracks' and vias' nets; with none selected, the whole board after you confirm; one undo step"
                                        }),
                                ],
                            ),
                            Button::new("via", "circle", "Via")
                                .enabled(!not_layout)
                                .selected(self.tool == Tool::Via)
                                .tip(if not_layout {
                                    "Place a through via on a net; switch to Layout to place"
                                } else {
                                    "Place a through via on a net"
                                }),
                            Button::new("tune", "dimension", "Tune")
                                .enabled(!not_layout && !project.tracks.is_empty())
                                .selected(self.tool == Tool::Tune)
                                .tip(if not_layout {
                                    "Meander a track to its length target; switch to Layout to tune"
                                } else if project.tracks.is_empty() {
                                    "Meander a track to its length target; route a track first"
                                } else {
                                    "Meander a track to its length target"
                                }),
                            Button::new("dimension", "dimension", "Dimension")
                                .selected(self.tool == Tool::Dimension)
                                .tip("Dimension a part to a face, edge, hole or board edge"),
                            Button::new("board-shape", "sketch", "Shape")
                                .enabled(!not_layout)
                                .tip(if not_layout {
                                    "Edit the board outline, cutouts and named edges as a sketch; switch to Layout to edit"
                                } else {
                                    "Edit the board outline, cutouts and named edges as a sketch"
                                }),
                            Button::family(
                                Button::new("place", "component", "Place")
                                    .enabled(!not_layout)
                                    .tip(if not_layout {
                                        "Place a part without pins (fiducial, mounting hole, logo) on the board; switch to Layout to place"
                                    } else {
                                        "Place a part without pins (fiducial, mounting hole, logo) on the board"
                                    }),
                                vec![
                                    Button::new("place", "component", "Place")
                                        .enabled(!not_layout)
                                        .tip(if not_layout {
                                            "Place a part without pins (fiducial, mounting hole, logo) on the board; switch to Layout to place"
                                        } else {
                                            "Place a part without pins (fiducial, mounting hole, logo) on the board"
                                        }),
                                    Button::new("place-fiducial", "part_fiducial", "Place fiducial")
                                        .enabled(!not_layout)
                                        .tip(if not_layout {
                                            "Place a global SMT fiducial on the board; switch to Layout to place"
                                        } else {
                                            "Place a global SMT fiducial on the active board side"
                                        }),
                                    Button::new("place-part", "component", "3D part")
                                        .selected(self.part_chooser.is_open())
                                        .tip("Place a parametric 3D part (nut, spacer, heatsink) from a part file"),
                                ],
                            ),
                            Button::new("make-block", "polygon", "Block")
                                .enabled(!not_layout && self.make_block().is_ok())
                                .tip(if not_layout {
                                    "Group selected parts into a block; switch to Layout to group"
                                } else if self.make_block().is_err() {
                                    "Select one or more parts to group into a block"
                                } else {
                                    "Group the selected parts into a dashed-border block"
                                }),
                        ]
                    },
                },
                Group {
                    label: "Fills",
                    tools: if self.is_3d() {
                        vec![
                            Button::new("refill", "update", "Refill")
                                .enabled(!project.fills.is_empty())
                                .tip("Compute the copper of every fill from the board as it is now"),
                        ]
                    } else {
                        vec![
                            Button::new("fill", "polygon", "Fill")
                                .enabled(!not_layout)
                                .selected(self.tool == Tool::Fill)
                                .tip(if not_layout {
                                    "Draw a copper fill outline; switch to Layout to draw"
                                } else {
                                    "Draw a copper fill outline"
                                }),
                            Button::new("keepout", "suppress", "Keepout")
                                .enabled(!not_layout)
                                .selected(self.tool == Tool::Keepout)
                                .tip(if not_layout {
                                    "Draw an area copper may not enter; switch to Layout to draw"
                                } else {
                                    "Draw an area copper may not enter"
                                }),
                            Button::new("text", "list", "Text")
                                .enabled(!not_layout)
                                .selected(self.tool == Tool::Text)
                                .tip(if not_layout {
                                    "Write text on the top or bottom silkscreen; switch to Layout to place"
                                } else {
                                    "Write text on the top or bottom silkscreen"
                                }),
                            Button::new("refill", "update", "Refill")
                                .enabled(!project.fills.is_empty())
                                .tip("Compute the copper of every fill from the board as it is now"),
                        ]
                    },
                },
                Group {
                    label: "Output",
                    tools: vec![
                        {
                            let plan_btn = Button::new(
                                "plan-overlay",
                                "polygon",
                                self.floorplan.layout_reference.ribbon_label(),
                            )
                            .enabled(!not_layout)
                            .selected(
                                !not_layout
                                    && self.floorplan.layout_reference
                                        != plan_card::LayoutPlanOverlay::Off,
                            )
                            .tip(if not_layout {
                                "Toggle lightweight floorplan reference zones & corridors in Layout view"
                            } else {
                                "Cycle lightweight floorplan reference overlay (Off / Outlines / Corridors)"
                            });
                            let pdn_btn = Button::new(
                                "pdn-heatmap",
                                "render_scene",
                                self.pdn_mode_mirror.ribbon_label(),
                            )
                            .enabled(!project.nets.is_empty())
                            .selected(
                                self.is_3d()
                                    && self.pdn_mode_mirror
                                        != crate::pdn_heatmap::PdnOverlayMode::Off,
                            )
                            .tip(
                                "Cycle 3D PDN / IR-drop GPU heatmap overlay (Off / Voltage drop / Current density)",
                            );
                            if self.is_3d() {
                                pdn_btn
                            } else {
                                Button::family(
                                    Button::new(
                                        "plan-overlay",
                                        "polygon",
                                        self.floorplan.layout_reference.ribbon_label(),
                                    )
                                    .enabled(!not_layout)
                                    .tip(if not_layout {
                                        "Toggle lightweight floorplan reference zones & corridors in Layout view"
                                    } else {
                                        "Cycle lightweight floorplan reference overlay (Off / Outlines / Corridors)"
                                    }),
                                    vec![plan_btn, pdn_btn],
                                )
                            }
                        },
                        Button::new("production", "export", "Production")
                            .selected(self.production.is_some())
                            .tip("Check the board and write Gerber, drill, assembly and drawing files"),
                    ],
                },
            ],
            notice: None,
        }
    }

    pub fn on_tab(&mut self, tab: &str) {
        match tab {
            "layout" => self.set_mode(PcbMode::Layout),
            "floorplan" => self.set_mode(PcbMode::Floorplan),
            "3d" => self.set_mode(PcbMode::ThreeD),
            _ => {}
        }
    }

    pub fn on_tool(&mut self, tool: &str, engine: &Engine) -> Option<Operation> {
        self.sync(engine);
        self.discard_staged();
        self.anchor_pick = None;
        if tool == "board-shape" && !self.needs_profile(&engine.project().rules, EDIT_SHAPE) {
            return None;
        }
        if let Some(operation) = self.shape_tool(tool, engine) {
            return operation;
        }
        match tool {
            "update" => {
                self.begin_update_pcb(engine);
                self.end_route();
                self.cancel_drag();
            }
            "select" => self.end_route(),
            "dimension" => {
                self.end_route();
                self.arm_dimension(true);
            }
            "route" if self.needs_profile(&engine.project().rules, "Can't route") => {
                if self.tool != Tool::Route {
                    self.reset_route();
                    self.route.ended = false;
                }
                self.tool = Tool::Route;
            }
            "autoroute" if self.needs_profile(&engine.project().rules, "Can't autoroute") => {
                self.end_route();
                self.floorplan.pending_autoroute = Some(layout::autoroute::AutorouteBrief {
                    allow_pin_swap: self.allow_pin_swap_autoroute,
                    ..layout::autoroute::AutorouteBrief::default()
                });
            }
            "pin-swap" if !self.is_3d() => {
                self.trigger_pin_swap_command(engine.project());
            }
            "fanout" if self.needs_profile(&engine.project().rules, "Can't run fanout") => {
                self.end_route();
                // Only the selected part's pads: without one, Fanout says
                // so and touches nothing (live QA BUG-S4-03 fanned out a
                // connector while a via was selected).
                let project = engine.project();
                let selected = self.fanout_parts(project);
                let instances: Vec<Id> = selected
                    .iter()
                    .copied()
                    .filter(|id| layout::autoroute::fanout_eligible(project, *id))
                    .collect();
                if selected.is_empty() {
                    self.tool_refused = Some(
                        "Can't fan out: select the BGA or fine-pitch part whose pads to escape"
                            .to_owned(),
                    );
                } else if instances.is_empty() {
                    let names: Vec<&str> = selected
                        .iter()
                        .filter_map(|id| project.instance(*id))
                        .map(|i| i.designator.as_str())
                        .collect();
                    self.tool_refused = Some(format!(
                        "Can't fan out {}: Fanout escapes BGA and fine-pitch (0.65 mm or \
                         less) parts with 8 or more SMD pads",
                        names.join(", ")
                    ));
                } else {
                    self.pending_fanout = Some(layout::autoroute::FanoutRequest {
                        instances,
                        ..Default::default()
                    });
                }
            }
            "tune-pairs" if self.needs_profile(&engine.project().rules, "Can't tune pairs") => {
                self.end_route();
                self.pending_tune_pairs =
                    Some(layout::autoroute::tune::TunePairsRequest::default());
            }
            "unroute-board" if !self.view_3d => {
                self.end_route();
                return self.unroute(engine.project());
            }
            "pdn-heatmap" => {
                self.set_mode(PcbMode::ThreeD);
                self.pending_pdn_cycle = true;
            }
            "via" if self.needs_profile(&engine.project().rules, "Can't place a via") => {
                self.end_route();
                self.tool = Tool::Via;
            }
            "tune" if self.needs_profile(&engine.project().rules, "Can't tune a track") => {
                self.end_route();
                self.tool = Tool::Tune;
            }
            "fill" if self.needs_profile(&engine.project().rules, "Can't draw a fill") => {
                self.end_route();
                self.tool = Tool::Fill;
                if self.fill_draw.net.is_none() {
                    self.fill_draw.net = self.highlighted;
                }
            }
            "keepout" => {
                self.end_route();
                self.tool = Tool::Keepout;
            }
            "text" if !self.view_3d => {
                self.end_route();
                self.tool = Tool::Text;
            }
            "production" => self.open_production(),
            "place-part" => self.open_part_chooser(),
            "place" => {
                self.end_route();
                self.place_request = true;
            }
            "place-fiducial" if !self.view_3d => {
                return self.request_place_fiducial(engine);
            }
            "make-block" => {
                if let Ok(op) = self.make_block() {
                    return Some(op);
                }
            }
            "refill" if !engine.project().fills.is_empty() => {
                return Some(Operation::Fill(layout::fill::FillCommand::Refill {
                    target: layout::fill::RefillTarget::All,
                }));
            }
            "plan-overlay" if self.mode == PcbMode::Layout => {
                self.cycle_layout_plan_overlay();
            }
            _ => {}
        }
        None
    }

    /// What the Properties card inspects.
    fn inspected(&self, project: &Project) -> Inspected {
        if self.update.is_open() {
            return Inspected::Review;
        }
        if !self.group.is_empty() {
            return Inspected::Group;
        }
        if let Some(id) = self.hole {
            return Inspected::Hole(id);
        }
        if let Some(id) = self.instance.filter(|id| project.instance(*id).is_some()) {
            return if project.placements.iter().any(|p| p.instance == id) {
                Inspected::Placement(id)
            } else {
                Inspected::Unplaced(id)
            };
        }
        if let Some(id) = self
            .via
            .filter(|id| project.vias.iter().any(|v| v.id == *id))
        {
            return Inspected::Via(id);
        }
        if let Some(id) = self.fill.filter(|id| project.fill(*id).is_some()) {
            return Inspected::Fill(id);
        }
        if let Some(id) = self.keepout.filter(|id| project.keepout(*id).is_some()) {
            return Inspected::Keepout(id);
        }
        if let Some(id) = self
            .board_text
            .filter(|id| project.board_text(*id).is_some())
        {
            return Inspected::BoardText(id);
        }
        if let Some(id) = self.block.filter(|id| project.block(*id).is_some()) {
            return Inspected::Block(id);
        }
        match self
            .track
            .filter(|id| project.tracks.iter().any(|t| t.id == *id))
        {
            Some(id) => Inspected::Track(id),
            None => Inspected::Board,
        }
    }

    pub fn header(&self, engine: &Engine) -> crate::shell::Header {
        use crate::shell::Header;
        let project = engine.project();
        match self.inspected(project) {
            Inspected::Review => Header::new("component", "Update PCB", "Review"),
            Inspected::Placement(id) | Inspected::Unplaced(id) => {
                // "R13 · 10 kΩ · R0603": designator, shown value, package.
                let designator = project.instance(id).map_or_else(String::new, |i| {
                    let value = instances::effective_fields(&project.library, i)
                        .unwrap_or_default()
                        .into_iter()
                        .find(|f| f.show_on_symbol)
                        .and_then(|f| f.text);
                    let package = instances::resolve(&project.library, i)
                        .ok()
                        .and_then(|r| r.physical)
                        .map(|p| p.package.meta.name.clone())
                        .filter(|n| !n.trim().is_empty());
                    std::iter::once(i.designator.clone())
                        .chain(value)
                        .chain(package)
                        .collect::<Vec<_>>()
                        .join(" · ")
                });
                let kind = if matches!(self.inspected(project), Inspected::Placement(_)) {
                    "Placement"
                } else {
                    "Not placed"
                };
                Header::new("component", designator, kind)
            }
            Inspected::Track(id) => {
                let net = project
                    .tracks
                    .iter()
                    .find(|t| t.id == id)
                    .map_or("", |t| project.net_name(t.net));
                Header::new("trace", format!("Track · {net}"), "Track")
            }
            Inspected::Via(id) => {
                let net = project
                    .vias
                    .iter()
                    .find(|v| v.id == id)
                    .map_or("", |v| project.net_name(v.net));
                Header::new("circle", format!("Via · {net}"), "Via")
            }
            Inspected::Fill(id) => {
                let title = project.fill(id).map_or_else(String::new, |f| {
                    let net = f.net.map_or("No net", |n| project.net_name(n));
                    if f.name.is_empty() {
                        format!("Fill · {net} · {}", f.layer.name())
                    } else {
                        format!("{} · {net}", f.name)
                    }
                });
                Header::new("polygon", title, "Fill")
            }
            Inspected::Block(id) => {
                let name = project.block(id).map_or("", |b| b.name.as_str());
                Header::new("select", name, "Block")
            }
            Inspected::Keepout(id) => {
                let name = project.keepout(id).map_or("", |k| k.name.as_str());
                let title = if name.is_empty() { "Keepout" } else { name };
                Header::new("suppress", title, "Keepout")
            }
            Inspected::BoardText(id) => {
                let title = project.board_text(id).map_or_else(String::new, |t| {
                    sparksmith_core::model::board_text::first_line(&t.text)
                });
                Header::new("list", title, "Board text")
            }
            Inspected::Hole(_) => Header::new("circle", "Mounting hole", "Board feature"),
            Inspected::Board => Header::new("plane", "Board", "Board"),
            Inspected::Group => Header::new(
                "select",
                format!("{} objects", self.group.len()),
                "Selection",
            ),
        }
    }

    /// What the subject slot shows: the update review, the Board setup
    /// dialog, the Route tool card while Route is armed in Layout, or the
    /// Properties card (docs/sidebar-ia.md, "Layout").
    pub fn subject(&self) -> Subject {
        if self.update.is_open() {
            Subject::Review
        } else if let Some(subject) = self.production_subject() {
            subject
        } else if let Some(subject) = self.rules_subject() {
            subject
        } else if self.interface.review.is_some() {
            Subject::Review
        } else if self.board_settings.is_some()
            || self.setup.is_some()
            || self.stackup.is_some()
            || self.net_classes.is_some()
            || self.signals.is_some()
            || self.variants.is_some()
        {
            Subject::Dialog
        } else if ((self.shape.active
            || matches!(
                self.tool,
                Tool::Route
                    | Tool::Via
                    | Tool::Fill
                    | Tool::Keepout
                    | Tool::Text
                    | Tool::Tune
                    | Tool::PinSwap
            ))
            && self.mode == PcbMode::Layout)
            || self.tool == Tool::Dimension
        {
            Subject::Tool
        } else {
            Subject::Properties
        }
    }

    /// The Properties card's frame: header, scroll key, footer and the
    /// reserved issue slot.
    pub fn card(&mut self, engine: &Engine) -> Inspector {
        let inspected = self.inspected(engine.project());
        Inspector {
            header: self.header(engine),
            subject: egui::Id::unique(("pcb-card", inspected)),
            footer: matches!(
                inspected,
                Inspected::Placement(_)
                    | Inspected::Track(_)
                    | Inspected::Via(_)
                    | Inspected::Fill(_)
                    | Inspected::Keepout(_)
                    | Inspected::BoardText(_)
                    | Inspected::Block(_)
                    | Inspected::Group
            ),
            issues: self.issue_slot(engine, inspected),
        }
    }

    /// The whole subject slot for the right column: the docked update
    /// review, the tool card, the Board setup dialog, or the Properties
    /// card with its pinned footer and issue slot. Refusals of this editor's fields and dialog are
    /// claimed here, the frame after they were refused.
    pub fn subject_slot(&mut self, ui: &mut Ui, engine: &Engine) -> CardResponse<Operation> {
        self.sync(engine);
        self.claim_refusals(ui.ctx());
        if let Some(operation) = self.part_chooser_frame(ui.ctx(), engine) {
            return CardResponse::output(Some(operation));
        }
        // A publish's record or a linked design's read, the frame it arrives.
        if let Some(operation) = self.interface_poll(ui.ctx(), engine) {
            return CardResponse::output(Some(operation));
        }
        match self.subject() {
            Subject::Dialog if self.production.is_some() && !self.update.is_open() => {
                self.production_slot(ui, engine)
            }
            Subject::Dialog | Subject::Review if self.rules.is_some() && !self.update.is_open() => {
                self.rules_slot(ui, engine)
            }
            Subject::Review if self.interface.review.is_some() && !self.update.is_open() => {
                self.interface_review_slot(ui, engine)
            }
            Subject::Tool if self.tool == Tool::Dimension => {
                CardResponse::output(self.dimension_card(ui))
            }
            Subject::Tool if self.shape.active => CardResponse::output(self.shape_card(ui, engine)),
            Subject::Tool if self.tool == Tool::Via => {
                CardResponse::output(self.via_tool_card(ui, engine.project()))
            }
            Subject::Tool if self.tool == Tool::Keepout => {
                CardResponse::output(self.keepout_tool_card(ui))
            }
            Subject::Tool if self.tool == Tool::Text => {
                self.text_tool_card(ui, engine.project());
                CardResponse::output(None)
            }
            Subject::Tool if self.tool == Tool::Fill => {
                CardResponse::output(self.fill_tool_card(ui, engine.project()))
            }
            Subject::Tool if self.tool == Tool::Tune => {
                self.tune_card(ui, engine.project(), engine.revision());
                CardResponse::output(None)
            }
            Subject::Tool if self.tool == Tool::PinSwap => {
                CardResponse::output(self.pin_swap_card(ui, engine.project()))
            }
            Subject::Tool => CardResponse::output(self.route_card(ui, engine.project())),
            Subject::Dialog if self.board_settings.is_some() => {
                CardResponse::output(self.board_settings_dialog(ui, engine))
            }
            Subject::Dialog if self.stackup.is_some() => {
                CardResponse::output(self.stackup_setup(ui, engine))
            }
            Subject::Dialog if self.signals.is_some() => self.signals_card(ui, engine),
            Subject::Dialog if self.variants.is_some() => self.variants_card(ui, engine),
            Subject::Dialog if self.setup.is_none() => self.net_classes_card(ui, engine),
            Subject::Dialog => CardResponse::output(self.board_setup(ui, engine)),
            // The review docks with its own header and pinned footer
            // (slice R1), in place of the Properties card.
            Subject::Review => CardResponse::output(self.update.show(ui, engine)),
            Subject::Properties if self.mode == PcbMode::Floorplan => {
                self.plan_card_slot(ui, engine)
            }
            Subject::Properties => {
                let inspector = self.card(engine);
                kit::card::card(ui, &inspector, |ui, region| match region {
                    Region::Body => self.inspector(ui, engine),
                    Region::Footer => self.footer(ui, engine),
                })
            }
        }
    }

    /// Take the refusals handed back for this editor's fields and dialog.
    fn claim_refusals(&mut self, ctx: &egui::Context) {
        for field in Field::ALL {
            if let Some(text) = refusal::claim(ctx, Origin::Field(field.id())) {
                self.errors.0.insert(field, text);
            }
        }
        if let Some(setup) = &mut self.setup {
            setup.claim(ctx);
        }
        if let Some(stackup) = &mut self.stackup {
            stackup.claim(ctx);
        }
    }

    /// Project the issue slot from `reports`, the window's one report of
    /// every area, which the Issues surface shares.
    pub fn share_reports(&mut self, reports: crate::issue_reports::SharedReports) {
        self.reports = reports;
        self.issue_slot = None;
    }

    /// The issue slot of `inspected`: its Board issues projected from the
    /// one report of every area ([`crate::issue_reports`]), kept until that
    /// report or the subject changes. `None` (an empty slot) when the
    /// query refuses or before the first report.
    fn issue_slot(&mut self, engine: &Engine, inspected: Inspected) -> Option<IssueSlot> {
        let Some(crate::issues::Answer::Report(whole)) = self.reports.latest(engine) else {
            return None;
        };
        let key = (crate::issue_reports::view_key(&whole, engine), inspected);
        if let Some((cached, slot)) = &self.issue_slot
            && *cached == key
        {
            return slot.clone();
        }
        let slot = issue_slot_of(engine, &whole, inspected);
        self.issue_slot = Some((key, slot.clone()));
        slot
    }

    /// Open the Update PCB review and frame the board with the parts it
    /// stages beside it, so the preview shows where they go.
    pub(super) fn begin_update_pcb(&mut self, engine: &Engine) {
        self.update.begin(engine, Change::SyncPcb {});
        // The review stages parts beside the board on the Layout canvas;
        // the 3D view (and its camera) stays as it was for later.
        if self.update.is_open() && self.view_3d {
            self.set_3d(false);
        }
        let board = engine.project().board_size_mm();
        let ghosts = self.update.marks().map(|m| m.ghosts).unwrap_or_default();
        if !ghosts.is_empty() {
            let reach = sparksmith_core::layout::staging::BOARD_MARGIN_MM;
            let (lo, hi) = ghosts.iter().fold(([0.0_f64, 0.0], board), |(lo, hi), g| {
                let p = g.position_mm();
                (
                    [lo[0].min(p[0] - reach), lo[1].min(p[1] - reach)],
                    [hi[0].max(p[0] + reach), hi[1].max(p[1] + reach)],
                )
            });
            self.overview_request = Some([lo, hi]);
        }
    }

    /// Whether an update review is open.
    #[cfg(test)]
    pub(crate) fn reviewing(&self) -> bool {
        self.update.is_open()
    }

    /// Open the Production Files dialog from desktop UI workflows (for example
    /// the Mission Control card when fabrication export needs user input).
    pub(crate) fn open_production_dialog(&mut self) {
        self.open_production();
    }

    /// Open the Production dialog for scripted website capture.
    pub(crate) fn open_production_for_capture(&mut self) {
        self.open_production();
    }

    /// Close the Production dialog for scripted website capture.
    pub(crate) fn close_production_for_capture(&mut self) {
        self.production = None;
    }

    /// Return the layout view to its fitted scale, zoomed out to show every
    /// part as well when some lie off the board (staged beside it).
    pub fn fit(&mut self, engine: &Engine) {
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        let project = engine.project();
        let board = Bounds::point([0.0, 0.0]).including(project.board_size_mm());
        let all = layout::staging::part_boxes(project)
            .into_values()
            .fold(board, Bounds::union);
        if all != board {
            self.overview_request = Some([all.min, all.max]);
        }
    }

    /// Frame the PCB 2D viewport onto a spatial spot or region and optionally
    /// focus `layer`.
    pub fn focus_spot_mm(&mut self, bounds_mm: [[f64; 2]; 2], layer: Option<CopperLayer>) {
        self.frame_request = Some(bounds_mm);
        if let Some(layer) = layer {
            self.layer = layer;
        }
    }

    /// The docked update review, for the app's Esc.
    pub fn review_mut(&mut self) -> &mut crate::update_preview::UpdatePreview {
        &mut self.update
    }

    /// Properties card body. The card header already names the selection, so
    /// the body starts with its first section.
    pub fn inspector(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        self.sync(engine);
        if self.update.is_open() {
            return self.update.show(ui, engine);
        }
        let project = engine.project();
        match self.inspected(project) {
            Inspected::Placement(id) => {
                let placement = project.placements.iter().find(|p| p.instance == id)?;
                let moved = self.placement_section(ui, project, placement);
                let tie = self.tie_section(ui, engine, id);
                let part = self.part_section(ui, engine, id);
                let exported = self.interface_part_section(ui, engine, id);
                moved.or(tie).or(part).or(exported)
            }
            Inspected::Unplaced(id) => {
                self.unplaced_section(ui, engine);
                self.tie_section(ui, engine, id)
            }
            Inspected::Track(id) => {
                let track = project.tracks.iter().find(|t| t.id == id)?;
                self.track_section(ui, project, track)
            }
            Inspected::Via(id) => {
                let via = project.vias.iter().find(|v| v.id == id)?;
                self.via_section(ui, project, via)
            }
            Inspected::Fill(id) => {
                let fill = project.fill(id)?;
                let content = (engine.opening(), engine.content_revision());
                self.fill_section(ui, project, content, fill)
            }
            Inspected::Hole(id) => {
                let board = project.board();
                let hole = board.holes.iter().find(|h| h.id == id)?;
                kit::section(ui, "pcb-hole", "Geometry", true, None, |ui| {
                    let mm = |v: f64| format!("{} mm", kit::number_text(v));
                    let at = hole.at_mm();
                    kit::value_row(ui, "Position", &format!("{}, {}", mm(at[0]), mm(at[1])));
                    kit::value_row(ui, "Drill", &mm(hole.drill_mm()));
                    kit::value_row(ui, "Plated", if hole.plated { "Yes" } else { "No" });
                    if let Some(diameter) = hole.pad_diameter_mm() {
                        kit::value_row(ui, "Washer diameter", &mm(diameter));
                    }
                });
                None
            }
            Inspected::Block(id) => self.block_section(ui, project, project.block(id)?),
            Inspected::Keepout(id) => self.keepout_section(ui, project, project.keepout(id)?),
            Inspected::BoardText(id) => self.board_text_section(ui, project.board_text(id)?),
            Inspected::Group => self.group_section(ui, project),
            Inspected::Board | Inspected::Review => {
                let renamed = self.board_section(ui, project);
                let shape = self.board_shape_section(ui, engine);
                // Edit shape… on a board without a profile is refused.
                let starts = matches!(
                    shape,
                    Some(Operation::Board(layout::outline::BoardCommand::StartSketch))
                );
                let shape =
                    shape.filter(|_| !starts || self.needs_profile(&project.rules, EDIT_SHAPE));
                let interface = self.interface_section(ui, engine);
                renamed.or(shape).or(interface)
            }
        }
    }

    fn tie_section(&mut self, ui: &mut Ui, engine: &Engine, id: Id) -> Option<Operation> {
        let instance = engine.project().instance(id)?;
        let waiting = self.anchor_pick;
        let operation = crate::ties::card(
            ui,
            engine,
            instance,
            &self.reports,
            &mut self.tie_group,
            Some(&mut self.anchor_pick),
        );
        if self.anchor_pick.is_some() && self.anchor_pick != waiting {
            self.end_route();
        }
        operation
    }

    /// The pinned footer's object actions: Rotate 90°, Flip and Schematic ›
    /// for a placement, Delete track for a track. Never Apply.
    pub fn footer(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        match self.inspected(project) {
            Inspected::Placement(id) => {
                let placement = project.placements.iter().find(|p| p.instance == id)?;
                self.placement_footer(ui, project, placement)
            }
            Inspected::Track(id) => {
                let track = project.tracks.iter().find(|t| t.id == id)?;
                track_card::track_footer(ui, track)
            }
            Inspected::Via(id) => {
                let via = project.vias.iter().find(|v| v.id == id)?;
                via_card::via_footer(ui, via)
            }
            Inspected::Fill(id) => fill_card::fill_footer(ui, project.fill(id)?),
            Inspected::Block(id) => self.block_footer(ui, project, project.block(id)?),
            Inspected::Keepout(id) => Self::keepout_footer(ui, project.keepout(id)?),
            Inspected::BoardText(id) => Self::board_text_footer(ui, project.board_text(id)?),
            Inspected::Group => self.group_footer(ui, project),
            _ => None,
        }
    }

    /// Delete or Backspace with the Select tool: the selected track, via or
    /// fill is deleted by the command its card's Delete button sends, one
    /// undo step (the engine refuses a locked one). `keys::pressed` never
    /// takes a plain key from a focused text field.
    /// Whether a selection is there that the delete key removes.
    pub fn can_delete(&self, project: &Project) -> bool {
        if self.view_3d {
            return false;
        }
        if self.shape.active {
            return self.shape.tool == board_shape::ShapeTool::Select
                && (!self.shape.selection.is_empty() || self.shape.dimension.is_some());
        }
        if self.dimension.is_some() && matches!(self.tool, Tool::Select | Tool::Dimension) {
            return true;
        }
        self.tool == Tool::Select
            && match self.inspected(project) {
                Inspected::Track(_)
                | Inspected::Via(_)
                | Inspected::Fill(_)
                | Inspected::Keepout(_)
                | Inspected::BoardText(_)
                | Inspected::Block(_) => true,
                Inspected::Group => self.delete_group().is_some(),
                _ => false,
            }
    }

    fn delete_key(&mut self, ui: &Ui, project: &Project) -> Option<Operation> {
        // A selected part dimension first: its part is selected with it.
        if self.dimension.is_some()
            && matches!(self.tool, Tool::Select | Tool::Dimension)
            && crate::keys::pressed(ui.ctx(), "pcb.delete")
        {
            return self.layout_dimension_delete();
        }
        if self.tool != Tool::Select {
            return None;
        }
        let operation = match self.inspected(project) {
            Inspected::Track(id) => Operation::Layout(LayoutCommand::DeleteObjects {
                objects: sparksmith_core::layout::several::Objects {
                    tracks: vec![id],
                    ..Default::default()
                },
            }),
            Inspected::Via(id) => Operation::Layout(LayoutCommand::DeleteObjects {
                objects: sparksmith_core::layout::several::Objects {
                    vias: vec![id],
                    ..Default::default()
                },
            }),
            Inspected::Fill(id) => Operation::Fill(layout::fill::FillCommand::Delete { id }),
            Inspected::Keepout(id) => {
                Operation::Fill(layout::fill::FillCommand::DeleteKeepout { id })
            }
            Inspected::BoardText(id) => Operation::Layout(LayoutCommand::DeleteText { id }),
            Inspected::Block(id) => Operation::Block(BlockCommand::Delete { ids: vec![id] }),
            Inspected::Group => {
                self.delete_group()?;
                if !crate::keys::pressed(ui.ctx(), "pcb.delete") {
                    return None;
                }
                return self.take_group_delete();
            }
            _ => return None,
        };
        crate::keys::pressed(ui.ctx(), "pcb.delete").then_some(operation)
    }

    /// The canvas's issue markers from the window's one report of every
    /// issue: the courtyard overlaps. Until the report of this state
    /// arrives the last one's stay.
    fn project_markers(&mut self, engine: &Engine) {
        let Some(crate::issues::Answer::Report(whole)) = self.reports.latest(engine) else {
            return;
        };
        let key = crate::issue_reports::view_key(&whole, engine);
        if self.markers.as_ref().is_some_and(|(at, _)| *at == key) {
            return;
        }
        self.markers = Some((key, Markers::of(&whole)));
    }

    /// The two parts of each courtyard overlap the canvas marks.
    fn courtyard_overlaps(&self) -> &[(Id, Id)] {
        self.markers.as_ref().map_or(&[], |(_, m)| &m.overlaps)
    }

    /// The pads the report finds unrouted.
    pub(super) fn unrouted_pads(
        &self,
    ) -> Option<&std::collections::BTreeSet<(Id, sparksmith_core::PadId)>> {
        self.markers.as_ref().map(|(_, m)| &m.unrouted)
    }

    pub fn canvas(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let confirmed = self.unroute_confirmation(ui.ctx(), engine.project());
        let operation = self.board_canvas(ui, engine);
        if let Some(why) = self.take_tool_refusal() {
            kit::toast::post(ui.ctx(), kit::severity::Level::Warning, why, Vec::new());
        }
        confirmed.or(operation)
    }

    fn board_canvas(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        self.sync(engine);
        self.settle_select_placed(engine);
        if let Some(operation) = self.poll_fiducial_place(ui.ctx(), engine) {
            return Some(operation);
        }
        if let Some(operation) = self.clear_placed_move(engine) {
            return Some(operation);
        }
        if self.shape.active {
            return self.shape_canvas(ui, engine);
        }
        let project = engine.project();
        let t = Tokens::get();
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        // Named for screen readers and UI automation, which find the board
        // by this name and its bounds.
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Canvas, true, "Board"));
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return None;
        }
        self.hover_card.card.begin(ui.ctx());
        // The board is drawn in all of `surface`, under the docked cards;
        // the view (fit, centre, locate) works in the part they leave clear.
        let surface = rect;
        let rect = crate::shell::canvas_clear(ui.ctx(), surface);
        self.layout_dimension_start(ui, engine);
        if response.dragged_by(PointerButton::Middle) {
            self.pan += response.drag_delta();
        }
        // The wheel, or a pinch (and Cmd/Ctrl+wheel), zooms about the
        // hovered board point: it stays under the cursor. Two fingers pan.
        let wheel = self.trackpad.read(ui, false);
        let board_size = project.board_size_mm();
        if response.contains_pointer() && wheel.moves() {
            self.pan += wheel.pan;
            let zoom =
                (self.zoom * wheel.scale_factor()).clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end());
            if zoom != self.zoom
                && let Some(p) = response.hover_pos()
            {
                self.pan = zoom_pan(rect, board_size, self.zoom, zoom, self.pan, p);
            }
            self.zoom = zoom;
        }
        if let Some(bounds) = self.frame_request.take() {
            (self.zoom, self.pan) = frame_view(rect, board_size, bounds, self.from_bottom);
        }
        if let Some(bounds) = self.overview_request.take() {
            (self.zoom, self.pan) = overview(rect, board_size, bounds, self.from_bottom);
        }
        // A table row's Locate: bring the object into view at this zoom.
        if let Some(at) = self.table.reveal.take() {
            let seen = board_view(rect, board_size, self.zoom, self.pan, self.from_bottom);
            let shown = seen.screen(at);
            if !rect.shrink(REVEAL_MARGIN).contains(shown) {
                self.pan += rect.center() - shown;
            }
        }
        let view = board_view(rect, board_size, self.zoom, self.pan, self.from_bottom);
        let scale = view.view.scale;
        let screen = |p: Point| view.screen(p);
        let world = |p: Pos2| view.world(p);
        self.view_centre = Some(world(rect.center()));
        let painter = ui.painter().with_clip_rect(surface);
        let metric = symbol_view::metric(&painter);
        self.block_details(&painter, view, project, engine.revision());
        let pointer = response
            .interact_pointer_pos()
            .or_else(|| ui.input(|i| i.pointer.hover_pos()));
        let cursor = pointer.map(world);
        // Strokes and text pick within a few pixels.
        let tolerance = f64::from(4.0 / scale);
        // The Fill tool's keys: Enter may close its outline into a fill.
        let (closed, fill_escaped) = if response.hovered() {
            self.fill_keys(ui)
        } else {
            (None, false)
        };
        let mut operation = closed;
        if self.route_start.is_some() {
            self.route.ended = false;
        }
        // Clicking a ribbon tool button (like Route) leaves egui widget focus
        // on that button, making `egui_wants_keyboard_input()` true even though
        // no text field is active. Use `text_edit_focused()` + `pressed_focused`
        // so Escape still exits armed tools while preserving Escape inside text
        // inputs (width, board size, etc.).
        let typing = ui.ctx().text_edit_focused();
        let can_escape = !fill_escaped
            && !typing
            && !matches!(self.subject(), Subject::Dialog)
            && (response.hovered() || self.tool != Tool::Select);
        if can_escape {
            let end =
                self.tool == Tool::Route && crate::keys::pressed_focused(ui.ctx(), "route.end");
            if self.tool == Tool::Dimension {
                // The Dimension tool's Esc: the chooser, the picks, then
                // the tool.
                if crate::keys::pressed_focused(ui.ctx(), "pcb.cancel") {
                    self.layout_dimension_cancel();
                }
            } else if end && (self.route_start.is_some() || self.route.ended) {
                // The first Esc ends the route, or follows one that has
                // just finished, and keeps Route; the next leaves it.
                self.finish_route();
                self.route.ended = false;
            } else if end || crate::keys::pressed_focused(ui.ctx(), "pcb.cancel") {
                if self.floorplan.drag.is_some() {
                    self.cancel_floorplan_drag();
                } else if self.cancel_block_outline_edit() {
                    // Exited block outline vertex drag or edit mode.
                } else {
                    // With Select and nothing under way, Esc clears the
                    // selection; otherwise it ends the tool or gesture first.
                    let idle = self.tool == Tool::Select
                        && self.drag.is_none()
                        && self.track_drag.is_none()
                        && self.corner_drag.is_none()
                        && self.legend_drag.is_none()
                        && self.fill_drag.is_none();
                    if idle {
                        if self.mode == PcbMode::Floorplan && self.floorplan.selected.is_some() {
                            self.floorplan.selected = None;
                        } else {
                            self.set_selection(None, None, None);
                        }
                    }
                    self.anchor_pick = None;
                    self.end_route();
                    self.cancel_drag();
                    self.discard_staged();
                }
            }
        }
        // The Route keys (`route_tool::ROUTE_KEYS`). A layer change during
        // a route puts a via at the pointer, which the next click routes
        // through.
        self.hover_at = None;
        self.hovered_board_at = cursor.filter(|_| response.hovered());
        if self.tool == Tool::PinSwap {
            self.update_pin_swap_hover(project, cursor.filter(|_| response.hovered()));
        }
        if self.tool == Tool::Route && response.hovered() {
            let at = cursor.map(|at| self.route_point(project, at, scale));
            self.hover_at = at;
            if let Some(why) = self.refuse_layer_change(project) {
                kit::toast::post(ui.ctx(), kit::severity::Level::Warning, why, Vec::new());
            }
            if let Some(back) = self.route_keys(ui, project, engine.revision(), at) {
                operation = Some(back);
            }
        }
        // The Tune tool: the segment under the pointer and its keys.
        if self.tool == Tool::Tune {
            self.tune_hover(project, cursor.filter(|_| response.hovered()), tolerance);
            if response.hovered() {
                self.tune_keys(ui, project);
            }
        }
        if self.tool == Tool::Route
            && self.route_start.is_some()
            && response.clicked_by(PointerButton::Secondary)
        {
            self.finish_route();
        }
        // Esc away from the board (over it, the cancel above took it).
        if self.tool != Tool::Select
            || (self.anchor_pick.is_some() && crate::keys::pressed(ui.ctx(), "pcb.cancel"))
        {
            self.anchor_pick = None;
        }
        kit::tool_cursor(
            ui,
            &response,
            self.tool != Tool::Select || self.anchor_pick.is_some(),
        );
        let double = self.tool == Tool::Route && response.double_clicked();
        if double {
            self.finish_route();
        }
        // Dragging a vertex or edge midpoint of a block's complex polygon
        // outline works in BOTH Layout and Floorplan modes when outline-edit
        // mode is active.
        if matches!(self.mode, PcbMode::Layout | PcbMode::Floorplan)
            && self.tool == Tool::Select
            && !self.update.is_open()
            && response.drag_started_by(PointerButton::Primary)
            && let Some(start) = ui.input(|i| i.pointer.press_origin()).or(pointer)
            && let Some((block_id, handle)) = self.block_outline_handle_at(project, view, start)
        {
            self.start_block_outline_drag(project, block_id, handle);
        }
        if self.blocks.outline_drag.is_some()
            && let Some(at) = cursor
        {
            self.update_block_outline_drag(project, at);
        }
        if response.drag_stopped_by(PointerButton::Primary) && self.blocks.outline_drag.is_some() {
            operation = self.finish_block_outline_drag();
        }
        // Double-clicking a vertex of an edited block outline removes it (when > 3 pts).
        if matches!(self.mode, PcbMode::Layout | PcbMode::Floorplan)
            && self.tool == Tool::Select
            && response.double_clicked()
            && let Some(at) = pointer
            && let Some((block_id, blocks::OutlineHandle::Vertex(i))) =
                self.block_outline_handle_at(project, view, at)
        {
            operation = self.remove_block_outline_vertex(project, block_id, i);
        }
        self.floorplan.hovered_canvas = if response.hovered()
            && self.floorplan.drag.is_none()
            && self.blocks.outline_drag.is_none()
        {
            pointer.and_then(|p| self.hit_floorplan_2d(project, view, p))
        } else {
            None
        };
        if self.mode == PcbMode::Floorplan
            && self.tool == Tool::Select
            && self.blocks.outline_drag.is_none()
            && !self.update.is_open()
            && response.drag_started_by(PointerButton::Primary)
            && let Some(start) = ui.input(|i| i.pointer.press_origin()).or(pointer)
            && let Some(hit) = self.hit_floorplan_2d(project, view, start)
        {
            self.start_floorplan_drag(ui.ctx(), project, hit, world(start));
        }
        if self.floorplan.drag.is_some()
            && let Some(at) = cursor
        {
            self.update_floorplan_drag(project, at);
        }
        if response.drag_stopped_by(PointerButton::Primary) && self.floorplan.drag.is_some() {
            operation = self.finish_floorplan_drag();
        }
        // A handle of the selected fill's outline drags the handle.
        if self.mode == PcbMode::Layout
            && self.tool == Tool::Select
            && self.blocks.outline_drag.is_none()
            && !self.update.is_open()
            && response.drag_started_by(PointerButton::Primary)
            && let Some(start) = ui.input(|i| i.pointer.press_origin()).or(pointer)
            && let Some((fill, handle)) = self.fill_handle_at(project, view, start)
        {
            self.fill_drag = Some(fill_tool::HandleDrag {
                fill,
                handle,
                to: world(start),
            });
        }
        if let (Some(drag), Some(at)) = (&mut self.fill_drag, cursor) {
            drag.to = snap(at);
        }
        if response.drag_stopped_by(PointerButton::Primary)
            && let Some(drag) = self.fill_drag.take()
            && let Some(fill) = project.fill(drag.fill)
            && let Some(outline) = drag.preview(fill)
        {
            operation = PcbEditor::fill_outline_edit(fill, outline);
        }
        // Double-clicking a vertex of the selected fill removes it.
        if self.mode == PcbMode::Layout
            && self.tool == Tool::Select
            && response.double_clicked()
            && let Some(at) = pointer
            && let Some((id, fill_tool::Handle::Vertex(i))) = self.fill_handle_at(project, view, at)
            && let Some(fill) = project.fill(id)
            && let Some(outline) = fill_tool::without_vertex(&fill.outline, i)
        {
            operation = PcbEditor::fill_outline_edit(fill, outline);
        }
        if self.mode == PcbMode::Layout
            && self.tool == Tool::Select
            && self.blocks.outline_drag.is_none()
            && self.fill_drag.is_none()
            && self.legend_drag.is_none()
            && self.anchor_pick.is_none()
            && !self.update.is_open()
            && response.drag_started_by(PointerButton::Primary)
        {
            let start = ui.input(|i| i.pointer.press_origin()).or(pointer);
            if let Some(start) = start {
                let at = world(start);
                // A track under the press drags with shove (`track_drag`).
                let hit = self.hit_at(project, at, tolerance, metric);
                // A silkscreen designator label drags independently of its part
                // body (including off-board labels and locked/held parts).
                let legend_wins =
                    self.pick_designator(project, at, tolerance, metric)
                        .filter(|l| {
                            self.group.is_empty()
                                && (self.instance == Some(l.instance)
                                    || (!matches!(
                                        hit,
                                        menu::Hit::Pad(..)
                                            | menu::Hit::Via(..)
                                            | menu::Hit::Track(..)
                                            | menu::Hit::Tie(..)
                                            | menu::Hit::BoardText(..)
                                    ) && self.pick_body(project, at).is_none()))
                        });
                // A kind the selection filter leaves out is not dragged.
                let part = self
                    .pick_instance(project, at, tolerance, metric)
                    .filter(|id| group::allows(&self.filter, group::Pick::Part(*id)));
                let add = ui.input(|i| i.modifiers.shift || i.modifiers.command);
                // ⇧ or ⌘, or a press on nothing a drag moves, draws a
                // selection rectangle; a press on a part of the group
                // drags the group's parts.
                // A via under the press drags, unless it moves with the
                // group's parts.
                let via = match hit {
                    menu::Hit::Via(id, _)
                        if !self.group.vias.contains(&id) || self.group.parts.is_empty() =>
                    {
                        Some(id)
                    }
                    _ => None,
                };
                let corner_hit = self.corner_hit_at(project, view, start, hit);
                let movable = matches!(hit, menu::Hit::Track(..) | menu::Hit::Block(_))
                    || corner_hit.is_some()
                    || legend_wins.is_some()
                    || part.is_some()
                    || via.is_some();
                if add || !movable {
                    self.box_from = Some(start);
                } else if let Some(target) = legend_wins {
                    self.set_selection(Some(target.instance), None, None);
                    self.legend_drag = legend_edit::LegendDrag::start(project, target, at);
                } else if let Some(id) = via {
                    self.select_hit(hit);
                    match project.via(id) {
                        Some(v) if v.locked => crate::kit::toast::post(
                            ui.ctx(),
                            kit::severity::Level::Warning,
                            "The via is locked; unlock it to move it",
                            Vec::new(),
                        ),
                        Some(v) => {
                            let vp = v.position_mm();
                            self.via_drag = Some((id, vp, at, vp));
                        }
                        None => {}
                    }
                } else if let Some(name) = self.grabbed(project, hit, part) {
                    if let Err(why) = self.start_group_drag(project, at) {
                        crate::kit::toast::post(
                            ui.ctx(),
                            kit::severity::Level::Warning,
                            format!("Can't move the selection with {name}: {why}"),
                            Vec::new(),
                        );
                    }
                } else if let Some(corner) = corner_hit
                    .filter(|c| c.layer == self.layer || !matches!(hit, menu::Hit::Block(_)))
                {
                    self.select_hit(menu::Hit::Track(corner.track, corner.net));
                    if self.needs_profile(&project.rules, "Can't drag the corner") {
                        self.corner_drag = Some(track_drag::CornerDrag::of(corner));
                    }
                } else if let menu::Hit::Block(id) = hit {
                    self.select_block(id);
                    if let Err(why) = self.start_block_drag(project, id, at) {
                        crate::kit::toast::post(
                            ui.ctx(),
                            kit::severity::Level::Warning,
                            why,
                            Vec::new(),
                        );
                    }
                } else if let menu::Hit::Track(id, _) = hit
                    && let Some(drag) = track_drag::TrackDrag::of(project, id, at)
                {
                    self.select_hit(hit);
                    if self.needs_profile(&project.rules, "Can't drag the track") {
                        self.track_drag = Some(drag);
                    }
                } else if let Some(id) = part {
                    self.set_selection(Some(id), None, None);
                    // A locked part, or one its dimensions hold in place,
                    // does not follow the pointer: the engine says why, in
                    // the words it would refuse the move with, before
                    // anything moves.
                    if let Some(error) = layout::move_refusal(project, id, self.shape.evaluator) {
                        crate::kit::toast::post(
                            ui.ctx(),
                            refusal::level(&error),
                            refusal::shown_error(&error),
                            Vec::new(),
                        );
                    } else if let Some(placement) =
                        project.placements.iter().find(|p| p.instance == id)
                    {
                        self.drag = Some((placement.clone(), at));
                    }
                }
            }
        }
        if let (Some(drag), Some(at)) = (&mut self.legend_drag, cursor) {
            drag.update(at);
        }
        if response.drag_stopped_by(PointerButton::Primary)
            && let Some(drag) = self.legend_drag.take()
        {
            operation = drag.finish();
        }
        if let (Some((_, from, grab, to)), Some(at)) = (&mut self.via_drag, cursor) {
            *to = snap([from[0] + at[0] - grab[0], from[1] + at[1] - grab[1]]);
        }
        if response.drag_stopped_by(PointerButton::Primary)
            && let Some((id, from, _, to)) = self.via_drag.take()
            && to != from
        {
            operation = Some(Operation::Layout(LayoutCommand::MoveVia {
                id,
                position: to,
            }));
        }
        if let (Some(drag), Some(at)) = (&mut self.group_drag, cursor) {
            drag.by = snap([at[0] - drag.grab[0], at[1] - drag.grab[1]]);
        }
        if response.drag_stopped_by(PointerButton::Primary) && self.group_drag.is_some() {
            operation = self.finish_group_drag();
        }
        let dragged_box = self
            .box_from
            .zip(ui.input(|i| i.pointer.latest_pos()))
            .map(|(from, to)| sparksmith_ui::selection::BoxSel::from_drag(from, to));
        if response.drag_stopped_by(PointerButton::Primary)
            && let Some(bx) = &dragged_box
        {
            self.box_from = None;
            let picked = self.box_pick(project, view, bx);
            let add = ui.input(|i| i.modifiers.shift || i.modifiers.command);
            self.finish_box(project, picked, add);
        }
        if let Some(at) = cursor {
            let alt = ui.input(|i| i.modifiers.alt);
            self.plan_track_drag(project, engine.revision(), at, alt);
            self.plan_corner_drag(project, engine.revision(), at, alt);
        }
        if response.drag_stopped_by(PointerButton::Primary) && self.track_drag.is_some() {
            operation = self.finish_track_drag(ui.ctx(), engine.revision());
        }
        if response.drag_stopped_by(PointerButton::Primary) && self.corner_drag.is_some() {
            operation = self.finish_corner_drag(ui.ctx(), engine.revision());
        }
        if let (Some((placement, start)), Some(at)) = (&self.drag, cursor) {
            let p_mm = placement.position_mm();
            let to = snap([p_mm[0] + at[0] - start[0], p_mm[1] + at[1] - start[1]]);
            // A dimensioned part slides along what holds it: the preview is
            // where the engine's move will land it.
            let landed = self.shape.evaluator.and_then(|ev| {
                layout::dimensions::landing(
                    project,
                    placement.instance,
                    layout::dimensions::PartPose {
                        position: to,
                        rotation_deg: placement.rotation_deg(),
                    },
                    ev,
                )
            });
            self.drag_position = Some(match landed {
                Some(Ok(pose)) => pose.position,
                _ => to,
            });
        }
        if response.drag_stopped_by(PointerButton::Primary)
            && let (Some((placement, _)), Some(position)) =
                (self.drag.take(), self.drag_position.take())
            && placement.position_mm() != position
        {
            operation = Some(Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance: placement.instance,
                    position,
                    rotation_deg: placement.rotation_deg(),
                    layer: placement.layer,
                }],
                copper: None,
            }));
        }
        // A right-click with Select opens the menu of what a click there
        // picks, selecting it first unless it is selected.
        if self.tool == Tool::Select
            && !self.update.is_open()
            && response.clicked_by(PointerButton::Secondary)
            && let (Some(at), Some(p)) = (cursor, pointer)
        {
            let hit = self.hit_at(project, at, tolerance, metric);
            let target = self.menu_select(hit);
            self.menu.open(p, target);
        }
        if response.clicked_by(PointerButton::Primary)
            && let Some(at) = cursor
        {
            if let Some(pick) = self.anchor_pick {
                let layers = self.seen();
                if let Some(pad) = self.pick_pad(at, |p| {
                    layers.pad(p) && p.instance != pick.instance && p.terminal.is_some()
                }) {
                    operation = Some(pick.place(pad.instance, pad.pad.id));
                    self.anchor_pick = None;
                }
            } else if self.tool == Tool::Via {
                operation = self.place_via(project, at, scale);
            } else if matches!(self.tool, Tool::Fill | Tool::Keepout) {
                operation = self.fill_click(view, at);
            } else if self.tool == Tool::Text {
                operation = self.text_click(project, at);
            } else if self.tool == Tool::Tune {
                operation = self.tune_click(ui.ctx(), project, engine.revision());
            } else if self.tool == Tool::PinSwap {
                operation = self.pin_swap_click(ui.ctx(), project, at);
            } else if self.tool == Tool::Route {
                if !double {
                    operation = self.route_click(project, engine.revision(), at, scale);
                    if let Some(why) = self.route.refused.take() {
                        kit::toast::post(ui.ctx(), kit::severity::Level::Warning, why, Vec::new());
                    }
                }
            } else if self.mode == PcbMode::Floorplan && self.tool == Tool::Select {
                if self
                    .block_outline_handle_at(project, view, screen(at))
                    .is_none()
                {
                    let hit = pointer.and_then(|p| self.hit_floorplan_2d(project, view, p));
                    self.floorplan.selected = hit.map(FloorplanSelection::from_hit);
                    if let Some(floorplan_paint::FloorplanHit::Block { id }) = hit {
                        self.select_block(id);
                    }
                }
            } else if self.layout_dimension_click(ui, project, &view, screen(at)) {
                // The Dimension tool's pick, or a click on a drawn
                // dimension: it selects it, a double-click opens its value
                // (shared with 3D).
            } else if ui.input(|i| i.modifiers.shift || i.modifiers.command) {
                // ⇧ or ⌘ adds what is under the pointer, or takes it out.
                let hit = self.hit_at(project, at, tolerance, metric);
                self.toggle_hit(hit, project);
            } else if self.fill_handle_at(project, view, screen(at)).is_none()
                && self
                    .block_outline_handle_at(project, view, screen(at))
                    .is_none()
            {
                // A click on a handle of the selected fill or edited block keeps it
                // selected, so a double-click there can remove the vertex.
                self.select_at(project, at, tolerance, metric);
            }
        }
        self.refresh_drag_airwires(engine);
        // The route step under the pointer, planned before the board is
        // drawn so the copper it shoves is drawn at its new place only.
        let route_end = match (self.route_start, cursor) {
            (Some(_), Some(at)) => Some(
                self.route_pad(project, at, scale)
                    .map(PlacedPad::center)
                    .unwrap_or_else(|| self.route_destination(project, at, scale)),
            ),
            _ => None,
        };
        if let Some(end) = route_end {
            let _ = self.route_plan(project, engine.revision(), end);
        }
        self.shoved = self
            .corner_drag_moved(engine.revision())
            .or_else(|| self.track_drag_moved(engine.revision()))
            .unwrap_or_else(|| self.route_moved(engine.revision()));
        self.paint_board(&painter, view, project);
        self.paint_legend_drag(&painter, view, project);
        self.paint_tie_points(&painter, |point, _| Some(view.screen(point)));
        if let Some(bx) = &dragged_box {
            crate::schematic_editor::paint_box(&painter, bx.clone());
        }
        self.paint_fill_handles(&painter, view, project);
        self.paint_corner_handles(
            &painter,
            view,
            project,
            pointer.filter(|_| response.hovered()),
            tolerance,
            metric,
        );
        self.paint_fill_draw(&painter, view, cursor);
        hold_mark::paint_marks(&painter, &view, project, |id| !self.part_hidden(id));
        // Part dimensions, the body traces and the Dimension tool, as in
        // 3D (`dimensions`).
        let hovered_part = match (self.tool, cursor) {
            (Tool::Select, Some(at)) if response.hovered() => self
                .pick_instance(project, at, tolerance, metric)
                .filter(|id| group::allows(&self.filter, group::Pick::Part(*id))),
            _ => None,
        };
        self.hover_board(hovered_part.map(group::Pick::Part));
        self.paint_cross_highlight(ui, &painter, view, project);
        let shown_pointer = pointer.filter(|_| response.hovered());
        if let Some(dimensioned) =
            self.layout_dimensions(ui, &painter, &view, engine, shown_pointer, hovered_part)
        {
            operation = Some(dimensioned);
        }
        self.layout_hover_card(ui, engine, &view, &response, (tolerance, metric), rect);
        // Slice R1: the docked review's canvas preview.
        if let Some(marks) = self.update.marks() {
            crate::update_preview::paint_board(
                &painter,
                project,
                &marks,
                screen,
                |id| {
                    let placement = project.placements.iter().find(|p| p.instance == id)?;
                    body_polygon(project, placement)
                },
                |placement| body_polygon(project, placement),
            );
        }
        if let Some(end) = route_end {
            self.paint_route_preview(&painter, view, project, end);
        }
        if let Some(at) = cursor {
            self.paint_track_drag(&painter, view, project, at);
            self.paint_corner_drag(&painter, view, project, at);
        }
        if self.tool == Tool::Tune {
            self.paint_tune_preview(&painter, view, project, engine.revision(), pointer);
        }
        if self.tool == Tool::PinSwap {
            self.paint_pin_swap(
                &painter,
                view,
                project,
                pointer.filter(|_| response.hovered()),
            );
        }
        if self.tool == Tool::Via
            && let Some(at) = cursor
            && response.hovered()
        {
            let at = self.via_point(at, scale);
            painter.circle_stroke(
                screen(at),
                (self.class_via_size(project).1 as f32 * scale / 2.0).max(4.0),
                Stroke::new(1.5, t.body_selected),
            );
        }
        let focus = crate::keys::labelled(ui.ctx(), self.focus.label(), "pcb.layer-focus");
        let corner_hint = self.corner_drag.is_some().then(|| {
            if let Some(why) = self.corner_drag_blocked_reason() {
                format!("Can't drag corner: {why} · Esc cancels")
            } else if cfg!(target_os = "macos") {
                "Drag corner (Option: off-grid) · Esc cancels".to_owned()
            } else {
                "Drag corner (Alt: off-grid) · Esc cancels".to_owned()
            }
        });
        let hint_text = if self.mode == PcbMode::Floorplan {
            format!(
                "Floorplan · {} copper · drag corners, shared edges, corridors or rough parts · Esc cancels{}",
                self.layer.name(),
                if self.from_bottom {
                    " · viewed from bottom"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "{} · {} copper · {focus} · grid 0.5 mm · {} airwires{}",
                match self.tool {
                    Tool::Route => "Route",
                    Tool::Via => "Via",
                    Tool::Fill => "Fill (A arcs, Enter closes)",
                    Tool::Keepout => "Keepout (A arcs, Enter closes)",
                    Tool::Text => "Text",
                    Tool::Tune => "Tune",
                    Tool::PinSwap if self.pin_swap.is_some() => {
                        "Swap pin (click green target pad, Esc cancels)"
                    }
                    Tool::PinSwap => "Swap pin (click a pad to swap, Esc cancels)",
                    Tool::Dimension => "Dimension",
                    Tool::Select if corner_hint.is_some() => {
                        corner_hint.as_deref().unwrap_or("Select / move")
                    }
                    Tool::Select if self.dragging_pair_half(project) => {
                        if cfg!(target_os = "macos") {
                            "Drag the pair (Option: this half alone)"
                        } else {
                            "Drag the pair (Alt: this half alone)"
                        }
                    }
                    Tool::Select if project.instances.is_empty() => {
                        "No parts yet: place them in Schematic, then Update PCB"
                    }
                    Tool::Select => "Select / move",
                },
                self.layer.name(),
                self.visible_airwires().len(),
                if self.from_bottom {
                    " · viewed from bottom"
                } else {
                    ""
                }
            )
        };
        kit::canvas_hint_clearing(&painter, rect, t.space_16, 4, &hint_text);
        if operation.is_none() {
            operation = self.delete_key(ui, project);
        }
        // ⌘R rotates the selected part as its card's Rotate 90° does.
        if operation.is_none()
            && self.tool == Tool::Select
            && let Inspected::Placement(id) = self.inspected(project)
            && project
                .placements
                .iter()
                .any(|p| p.instance == id && !p.locked)
            && crate::keys::pressed(ui.ctx(), "pcb.rotate")
        {
            operation = self.menu_act(engine, menu::Act::Rotate(id));
        }
        // And the selected block, as its card's does.
        if operation.is_none()
            && self.tool == Tool::Select
            && let Inspected::Block(id) = self.inspected(project)
            && crate::keys::pressed(ui.ctx(), "pcb.rotate")
        {
            let turn = blocks::turn();
            blocks::name_move(ui.ctx(), project, id, &turn);
            operation = Some(Operation::Block(turn.command(id)));
        }
        crate::review_pins_ui::paint_layout_review_pins(ui, &painter, surface, |x_nm, y_nm| {
            view.screen([x_nm as f64 / 1_000_000.0, y_nm as f64 / 1_000_000.0])
        });
        let visible_copper: Vec<CopperLayer> = project
            .stackup
            .layers()
            .into_iter()
            .filter(|&layer| self.layers.copper_layer(layer))
            .collect();
        let _ = crate::spot_tool::handle_pcb_canvas(
            ui,
            &painter,
            surface,
            project,
            Some(self.layer),
            &visible_copper,
            |p| view.world(p),
            |w| view.screen(w),
        );
        let active_ws = if self.mode == PcbMode::Floorplan {
            "floorplan"
        } else {
            "layout"
        };
        crate::collab_ui::paint_active_workspace_presence(
            &painter,
            active_ws,
            |pos_nm| {
                Some(view.screen([
                    pos_nm[0] as f64 / 1_000_000.0,
                    pos_nm[1] as f64 / 1_000_000.0,
                ]))
            },
            |item_id| {
                let placement = project.placements.iter().find(|p| {
                    project.instance(p.instance).is_some_and(|inst| {
                        inst.designator == item_id || format!("inst:{}", inst.id) == item_id
                    })
                })?;
                let corners = self.cross_corners(project, placement)?;
                let mut r = Rect::NOTHING;
                for corner in corners {
                    r.extend_with(view.screen(corner));
                }
                r.is_positive().then_some(r)
            },
        );
        if let Some(pill) = self.pills(ui, rect, project) {
            operation = Some(pill);
        }
        if let Some(menu) = self.show_menu(ui.ctx(), engine) {
            operation = Some(menu);
        }
        operation
    }

    /// The text of the canvas pill: the route in progress (its net, width,
    /// layer, posture and router mode, each with the key that steps it),
    /// else the highlighted net; `None` without either. A pair route names
    /// the pair and the width both halves are routed at, which W does not
    /// step.
    fn pill_text(&self, ctx: &egui::Context, project: &Project) -> Option<String> {
        match (self.route_start, self.net, self.highlighted) {
            (Some(_), Some(net), _) => {
                let pair = self
                    .route
                    .pair
                    .as_ref()
                    .and_then(|p| project.rules.diff_pair(p.pair))
                    .zip(self.pair_width_gap(project));
                let (name, width) = match pair {
                    Some((pair, (width, _))) => {
                        (format!("pair {}", pair.name), impedance_view::mm(width))
                    }
                    None => (
                        project.net_name(net).to_owned(),
                        crate::keys::labelled(
                            ctx,
                            &format!("{} mm", kit::number_text(self.width)),
                            "route.width-next",
                        ),
                    ),
                };
                Some(format!(
                    "Routing {name} · {width} · {} · {} · {}",
                    self.layer_label(ctx),
                    crate::keys::labelled(ctx, self.route.posture.label(), "route.posture"),
                    crate::keys::labelled(ctx, self.route.mode.label(), "route.router-mode-next"),
                ))
            }
            (None, _, Some(net)) if project.net(net).is_some() => {
                Some(format!("{} highlighted", project.net_name(net)))
            }
            _ => None,
        }
    }

    /// Pills for the persistent modes, top-centre of the canvas: the route
    /// in progress, else the highlighted net; × ends the mode. Under it,
    /// the active assembly variant's ([`Self::variant_pill`]).
    fn pills(&mut self, ui: &mut Ui, rect: Rect, project: &Project) -> Option<Operation> {
        let mut row = 0;
        if let Some(text) = self.pill_text(ui.ctx(), project) {
            row = 1;
            if pill_at(ui, rect, 0, &text).closed {
                if self.route_start.is_some() {
                    self.finish_route();
                } else {
                    self.highlighted = None;
                }
            }
        }
        self.variant_pill(ui, rect, project, row)
    }

    /// The active assembly variant's pill ("Lite variant"), in pill row
    /// `row` of the view at `rect`, PCB 2D and 3D alike: a click opens
    /// the Assembly variants card to switch, × makes the default active.
    /// None while the default is active.
    pub fn variant_pill(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        project: &Project,
        row: usize,
    ) -> Option<Operation> {
        let variant = project.variants.active()?;
        let pill = pill_at(ui, rect, row, &format!("{} variant", variant.name));
        if pill.clicked {
            self.open_variants();
        }
        pill.closed.then(|| {
            refusal::mark(ui.ctx(), Origin::Command);
            Operation::Variant(
                sparksmith_core::instances::variants::VariantCommand::SetActive { variant: None },
            )
        })
    }

    /// The pad a route click at `at` snaps to: a visible pad with a net and
    /// copper on the routing layer whose exact outline is under the pointer
    /// or within 8 pixels of it. The nearest outline wins; among pads the
    /// pointer is inside, the nearest centre.
    fn route_snap(&self, at: Point, scale: f32) -> Option<&PlacedPad> {
        let reach = f64::from(8.0 / scale);
        let seen = self.seen();
        // During a route, a pad of the routed net beats a nearer one of
        // another net.
        let routed = self.route_start.and(self.net);
        let other = |p: &PlacedPad| routed.is_some_and(|n| p.net != Some(n));
        self.board_pads
            .iter()
            .filter(|b| {
                let p = &b.placed;
                p.net.is_some() && p.on_copper(self.layer) && seen.pad(p)
            })
            .map(|b| {
                (
                    b,
                    b.outline.distance(at, true),
                    sparksmith_core::geometry::distance(b.placed.center(), at),
                )
            })
            .filter(|(_, edge, _)| *edge < reach)
            .min_by(|a, b| {
                other(&a.0.placed)
                    .cmp(&other(&b.0.placed))
                    .then(a.1.total_cmp(&b.1))
                    .then(a.2.total_cmp(&b.2))
            })
            .map(|(b, _, _)| &b.placed)
    }

    /// During a route, a visible pad of the routed net within 8 pixels of
    /// `at` that has no copper on the routing layer (a top pad while the
    /// route is on Inner 1), with the stackup layer its copper is on.
    fn route_pad_elsewhere(&self, at: Point, scale: f32) -> Option<(&PlacedPad, CopperLayer)> {
        let net = self.route_start.and(self.net)?;
        let reach = f64::from(8.0 / scale);
        let seen = self.seen();
        self.board_pads
            .iter()
            .filter(|b| {
                let p = &b.placed;
                p.net == Some(net) && !p.on_copper(self.layer) && seen.pad(p)
            })
            .filter_map(|b| {
                let layer = self
                    .stack
                    .iter()
                    .copied()
                    .find(|l| b.placed.on_copper(*l))?;
                Some((b, layer, b.outline.distance(at, true)))
            })
            .filter(|(_, _, edge)| *edge < reach)
            .min_by(|a, b| a.2.total_cmp(&b.2))
            .map(|(b, layer, _)| (&b.placed, layer))
    }

    /// The pad a route step at `at` snaps to: not another net's pad while
    /// copper of the routed net is just as close.
    fn route_pad(&self, project: &Project, at: Point, scale: f32) -> Option<&PlacedPad> {
        self.route_snap(at, scale).filter(|pad| {
            self.route_start.is_none()
                || pad.net == self.net
                || (self.track_end(at, scale, self.net, None).is_none()
                    && self.net_track_point(project, at, scale).is_none())
        })
    }

    /// Where a route click or V at `at` lands: the end of a track of the
    /// routed net within 8 pixels, else the nearest point of such a track
    /// on the routing layer during a route, else the 0.5 mm grid. A layer
    /// change at a track end continues that track through a via.
    fn route_point(&self, project: &Project, at: Point, scale: f32) -> Point {
        if let Some(point) = self.pair_point(at, scale) {
            return point;
        }
        self.track_end(at, scale, self.net, None)
            .or_else(|| self.net_track_point(project, at, scale))
            .unwrap_or_else(|| snap(at))
    }

    /// Where a route step to `at` ends: [`Self::route_point`], but only at
    /// the end of a track on the routing layer. A step ending on another
    /// layer's track end would leave its own end joining nothing.
    pub(super) fn route_destination(&self, project: &Project, at: Point, scale: f32) -> Point {
        if let Some(point) = self.pair_point(at, scale) {
            return point;
        }
        self.track_end(at, scale, self.net, Some(self.layer))
            .or_else(|| self.net_track_point(project, at, scale))
            .unwrap_or_else(|| snap(at))
    }

    /// The nearest end of a visible track (of `net` and on `on`, if given)
    /// within 8 pixels of `at`.
    fn track_end(
        &self,
        at: Point,
        scale: f32,
        net: Option<Id>,
        on: Option<CopperLayer>,
    ) -> Option<Point> {
        let reach = f64::from(8.0 / scale);
        let seen = self.seen();
        self.track_ends
            .iter()
            .filter(|(end, track_net, layer)| {
                net.is_none_or(|n| n == *track_net)
                    && on.is_none_or(|l| l == *layer)
                    && seen.copper_layer(*layer)
                    && sparksmith_core::geometry::distance(*end, at) < reach
            })
            .min_by(|a, b| {
                let d = |p: Point| sparksmith_core::geometry::distance(p, at);
                d(a.0).total_cmp(&d(b.0))
            })
            .map(|(end, _, _)| *end)
    }

    /// Where the Via tool places a via for a click at `at`: a track end
    /// within 8 pixels, else the 0.5 mm grid.
    fn via_point(&self, at: Point, scale: f32) -> Point {
        self.track_end(at, scale, None, None)
            .unwrap_or_else(|| snap(at))
    }

    /// The via the Via tool places for a click at `at`: on the net of the
    /// pad, via or track under the pointer, else the chosen net. `None`
    /// without a net.
    fn place_via(&mut self, project: &Project, at: Point, scale: f32) -> Option<Operation> {
        let layers = self.seen();
        let position = self.via_point(at, scale);
        let under = self
            .pick_pad(at, |p| layers.pad(p))
            .and_then(|p| p.net)
            .or_else(|| {
                project
                    .tracks
                    .iter()
                    .rev()
                    .find(|t| {
                        layers.copper_layer(t.layer)
                            && (layout::track_contains(t, at, 0.0)
                                || t.start_mm() == position
                                || t.end_mm() == position)
                    })
                    .map(|t| t.net)
            });
        let Some(net) = under.or(self.net) else {
            // Nothing to take the net from (live QA BUG-S4-04): say so
            // instead of doing nothing.
            self.tool_refused = Some(
                "Can't place a via here: click a pad or track for its net, or choose the \
                 via's Net in the tool card"
                    .to_owned(),
            );
            return None;
        };
        self.net = Some(net);
        self.route_highlight(Some(net));
        Some(Operation::Layout(LayoutCommand::AddVia {
            via: layout::ViaRequest {
                tenting: if self.via_tented(project) {
                    sparksmith_core::model::ViaTenting::Both
                } else {
                    sparksmith_core::model::ViaTenting::None
                },
                fill: self.via_fill,
                ..layout::class_via(project, net, position)
            },
        }))
    }

    /// The topmost visible via whose pad is under `at`.
    /// The visible via under `at`, or within `tolerance` of its ring (a
    /// few pixels, as tracks pick): a via in a pour is a few pixels wide,
    /// and a click just off it must not fall through to the pour (run 4,
    /// D1). The nearest wins when several are in reach.
    fn pick_via<'a>(&self, project: &'a Project, at: Point, tolerance: f64) -> Option<&'a Via> {
        let seen = self.seen();
        project
            .vias
            .iter()
            .rev()
            .filter(|via| seen.via(via, &self.stack) && !self.via_hidden(via.id))
            .filter_map(|via| {
                let (c, r) = self.layout_copper.via_extent(via.id)?;
                let gap = sparksmith_core::geometry::distance(c, at) - r;
                (gap <= tolerance.max(0.0)).then_some((via, gap.max(0.0)))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(via, _)| via)
    }

    /// The topmost (last drawn) visible pad under `at`, against the cached
    /// board outlines.
    fn pick_pad(&self, at: Point, visible: impl Fn(&PlacedPad) -> bool) -> Option<&PlacedPad> {
        self.board_pads
            .iter()
            .rev()
            .find(|b| visible(&b.placed) && !self.pads_hidden(b.placed.instance) && b.contains(at))
            .map(|b| &b.placed)
    }

    /// Select what a click at `at` hits, topmost first among visible
    /// layers: a pad (and its net), a track, then a part by its graphics or
    /// outline; empty board clears the selection.
    fn select_at(&mut self, project: &Project, at: Point, tolerance: f64, metric: TextMetric) {
        let hit = self.hit_at(project, at, tolerance, metric);
        self.select_hit(hit);
    }

    /// What a click at `at` picks: a visible pad, via, track, block border,
    /// part body, then fill. A track picks within `tolerance` (a few pixels) of its
    /// copper, so a thin one is easy to hit; the active layer's tracks
    /// come first, then the one whose copper is nearest, topmost on a tie.
    fn hit_at(
        &self,
        project: &Project,
        at: Point,
        tolerance: f64,
        metric: TextMetric,
    ) -> menu::Hit {
        use menu::Hit;
        let layers = self.seen();
        let track = project
            .tracks
            .iter()
            .rev()
            .filter(|track| {
                layers.copper_layer(track.layer)
                    && !self.track_hidden(track.id)
                    && layout::track_contains(track, at, tolerance)
            })
            .min_by(|a, b| {
                let gap = |t: &sparksmith_core::Track| {
                    (sparksmith_core::geometry::segment_distance(at, t.start_mm(), t.end_mm())
                        - t.width_mm() / 2.0)
                        .max(0.0)
                };
                (a.layer != self.layer)
                    .cmp(&(b.layer != self.layer))
                    .then(gap(a).total_cmp(&gap(b)))
            });
        // The selection filter leaves kinds out: a click passes through
        // them to what lies below (a 3D click asks the same rule).
        let pass = |hit: Hit| {
            group::Pick::of(hit)
                .is_some_and(|p| group::allows(&self.filter, p))
                .then_some(hit)
        };
        self.layout_copper
            .bridges
            .iter()
            .rev()
            .find(|b| {
                layers.copper_layer(b.layer) && !self.pads_hidden(b.instance) && b.mesh.contains(at)
            })
            .and_then(|b| pass(Hit::Tie(b.instance, b.group)))
            .or_else(|| {
                self.pick_pad(at, |p| layers.pad(p))
                    .and_then(|pad| pass(self.pad_hit(pad.instance, pad.pad.id, pad.net)))
            })
            .or_else(|| {
                self.pick_via(project, at, tolerance)
                    .and_then(|via| pass(Hit::Via(via.id, via.net)))
            })
            .or_else(|| {
                self.pick_keepout(project, at, tolerance, true)
                    .map(Hit::Keepout)
            })
            .or_else(|| {
                track
                    .filter(|t| t.layer == self.layer)
                    .and_then(|track| pass(Hit::Track(track.id, track.net)))
            })
            .or_else(|| {
                self.pick_board_text(at, tolerance, metric)
                    .map(Hit::BoardText)
            })
            .or_else(|| {
                // A block's border runs along its parts' courtyards: on it
                // the block, on a part's body the part.
                self.pick_body(project, at)
                    .is_none()
                    .then(|| self.pick_block(at, tolerance))
                    .flatten()
                    .and_then(|id| pass(Hit::Block(id)))
            })
            .or_else(|| {
                // When editing a surface layer (Top/Bottom), components mounted
                // on that active side win over far-side or inner-layer tracks
                // running underneath them (prevents hidden Bottom tracks from
                // stealing clicks on Top-side parts).
                let side = self.layer.side()?;
                self.pick_instance(project, at, tolerance, metric)
                    .filter(|&id| project.placement_of(id).is_some_and(|p| p.layer == side))
                    .and_then(|instance| pass(Hit::Part(instance)))
            })
            .or_else(|| {
                track
                    .filter(|t| t.layer != self.layer)
                    .and_then(|track| pass(Hit::Track(track.id, track.net)))
            })
            .or_else(|| {
                self.pick_instance(project, at, tolerance, metric)
                    .and_then(|instance| pass(Hit::Part(instance)))
            })
            .or_else(|| {
                board_shape_ui::sketch_of(project)?
                    .solved
                    .holes
                    .iter()
                    .find(|h| {
                        sparksmith_core::geometry::distance(h.at_mm(), at)
                            <= h.pad_diameter_mm().unwrap_or(h.drill_mm()) / 2.0
                    })
                    .map(|h| Hit::Hole(h.id))
            })
            .or_else(|| {
                self.pick_fill(project, at, tolerance)
                    .and_then(|fill| pass(Hit::Fill(fill.id, fill.net)))
            })
            .or_else(|| {
                self.pick_keepout(project, at, tolerance, false)
                    .map(Hit::Keepout)
            })
            .unwrap_or(Hit::Nothing)
    }

    fn pad_hit(&self, instance: Id, pad: sparksmith_core::PadId, net: Option<Id>) -> menu::Hit {
        match self.board_ties.group_of_pad(instance, pad) {
            Some(group) => menu::Hit::Tie(instance, group),
            None => {
                let terminal = self
                    .board_pads
                    .iter()
                    .find(|bp| bp.placed.instance == instance && bp.placed.pad.id == pad)
                    .and_then(|bp| bp.placed.terminal.map(|ep| ep.terminal));
                menu::Hit::Pad(instance, terminal, net)
            }
        }
    }

    /// Select what a 3D click picks, as a Layout click on the same object
    /// does ([`Self::select_hit`]): a pad selects its part and lights the
    /// pad's net (pads are not selected on their own in either view).
    /// `along` is the bodies under the pointer, nearest first; the first
    /// the selection filter allows is picked ([`Self::selectable_body`]).
    pub fn select_picked(&mut self, along: &[&sparksmith_solidcraft::project::Source]) {
        use menu::Hit;
        let Some(s) = self.selectable_body(along) else {
            return self.select_hit(Hit::Nothing);
        };
        if let Some(hole) = &s.hole {
            return self.select_hit(Hit::Hole(hole.id));
        }
        if let (Some(instance), Some(tie)) = (s.instance, &s.tie) {
            return self.select_hit(Hit::Tie(instance, tie.group));
        }
        if let (Some(instance), Some(pad)) = (s.instance, s.pad) {
            return self.select_hit(self.pad_hit(instance, pad, s.net));
        }
        match (s.instance, s.via, s.fill, s.track) {
            (None, Some(via), ..) => self.select_via(via, s.net),
            (_, _, Some(fill), _) => self.select_fill(fill, s.net),
            (Some(instance), ..) => self.select_hit(Hit::Part(instance)),
            (None, None, None, Some(track)) => self.set_selection(None, Some(track), s.net),
            _ => self.select_hit(Hit::Nothing),
        }
    }

    /// Select what a 3D click picked while the net is followed. `picked` is
    /// the view's pick (the followed copper seen through the faded bodies
    /// in front of it) and `along` every body under the pointer, nearest
    /// first. A click whose nearest body is a part's own (its package, not
    /// a pad) follows the net of that part's pad under the pointer, seen
    /// through the faded package; with none of its pads there the part is
    /// selected and the followed net kept, never another of its nets. The
    /// selection filter decides as for any 3D click.
    pub fn select_picked_following(
        &mut self,
        picked: Option<&sparksmith_solidcraft::project::Source>,
        along: &[&sparksmith_solidcraft::project::Source],
    ) {
        let part = along
            .first()
            .and_then(|s| s.package_instance())
            .filter(|&id| group::allows(&self.filter, group::Pick::Part(id)));
        let Some(instance) = part else {
            let picks: Vec<_> = picked.into_iter().chain(along.iter().copied()).collect();
            return self.select_picked(&picks);
        };
        let net = self.highlighted;
        match along
            .iter()
            .filter(|s| s.instance == Some(instance))
            .find_map(|s| Some((s.pad?, s.net.or(net))))
        {
            Some((pad, net)) => self.select_hit(self.pad_hit(instance, pad, net)),
            None => self.set_selection(Some(instance), None, net),
        }
    }

    /// Select what `hit` picked (nothing clears the selection).
    fn select_hit(&mut self, hit: menu::Hit) {
        use menu::Hit;
        match hit {
            Hit::Pad(instance, terminal, net) => {
                self.set_selection(Some(instance), None, net);
                self.selected_pad = terminal.map(|t| (instance, t));
            }
            Hit::Via(id, net) => {
                self.selected_pad = None;
                self.select_via(id, Some(net));
            }
            Hit::Track(id, net) => {
                self.selected_pad = None;
                self.set_selection(None, Some(id), Some(net));
            }
            Hit::Tie(instance, group) => {
                self.selected_pad = None;
                self.set_selection(Some(instance), None, None);
                self.tie_group = Some(group);
            }
            Hit::Part(instance) => {
                self.selected_pad = None;
                self.set_selection(Some(instance), None, None);
            }
            Hit::Fill(id, net) => {
                self.selected_pad = None;
                self.select_fill(id, net);
            }
            Hit::Block(id) => {
                self.selected_pad = None;
                self.select_block(id);
            }
            Hit::Hole(id) => {
                self.selected_pad = None;
                self.set_selection(None, None, None);
                self.hole = Some(id);
            }
            Hit::Keepout(id) => {
                self.selected_pad = None;
                self.select_keepout(id);
            }
            Hit::BoardText(id) => {
                self.selected_pad = None;
                self.select_board_text(id);
            }
            Hit::Nothing => {
                self.selected_pad = None;
                self.set_selection(None, None, None);
            }
        }
    }

    /// The part under `at`: its visible pads, then its visible graphics,
    /// then its package envelope.
    fn pick_instance(
        &self,
        project: &Project,
        at: Point,
        tolerance: f64,
        metric: TextMetric,
    ) -> Option<Id> {
        let layers = self.seen();
        self.pick_pad(at, |p| layers.pad(p))
            .map(|p| p.instance)
            .or_else(|| {
                layout::pick_graphic(&self.graphics, at, tolerance, metric, |g| {
                    layers.drawing(g.layer) && g.instance().is_some_and(|i| !self.part_hidden(i))
                })
                .and_then(PlacedGraphic::instance)
            })
            .or_else(|| self.pick_body(project, at))
    }

    /// The part whose package envelope holds `at`.
    fn pick_body(&self, project: &Project, at: Point) -> Option<Id> {
        project
            .placements
            .iter()
            .rev()
            .find(|p| {
                !self.part_hidden(p.instance)
                    && body_polygon(project, p)
                        .is_some_and(|polygon| layout::point_in_polygon(at, &polygon))
            })
            .map(|p| p.instance)
    }

    /// How far the dragged placement's preview has moved `instance`.
    fn drag_delta(&self, instance: Id) -> Point {
        if let Some(drag) = &self.group_drag
            && drag.parts.iter().any(|p| p.instance == instance)
        {
            return drag.by;
        }
        match (&self.drag, self.drag_position) {
            (Some((placement, _)), Some(position)) if placement.instance == instance => {
                let p = placement.position_mm();
                [position[0] - p[0], position[1] - p[1]]
            }
            _ => [0.0, 0.0],
        }
    }

    /// Paint the board as seen from the chosen side, far side first: its
    /// drawings, then its copper, through-hole copper, the near copper,
    /// holes, then the near drawings, airwires, outlines and labels.
    fn paint_board(&self, painter: &egui::Painter, view: BoardView, project: &Project) {
        let canvas_clear = crate::shell::canvas_clear(painter.ctx(), painter.clip_rect());
        let t = Tokens::get();
        let ink = BoardInk::get();
        let scale = view.view.scale;
        let screen = |p: Point| view.screen(p);
        let near = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        let far = opposite(near);
        let board_size = project.board_size_mm();
        if project.board_shape.is_rectangle() {
            let board = [
                [0.0, 0.0],
                [board_size[0], 0.0],
                board_size,
                [0.0, board_size[1]],
            ];
            painter.add(Shape::convex_polygon(
                board.map(screen).to_vec(),
                ink.board,
                Stroke::new(1.5, t.body_edge),
            ));
        } else {
            board_shape_ui::paint_solved(
                painter,
                &view,
                &project.board(),
                self.hole,
                &ink,
                Stroke::new(1.5, t.body_edge),
            );
        }
        let grid_step = if scale < 6.0 { 5 } else { 1 };
        for x in (0..=board_size[0] as usize).step_by(grid_step) {
            painter.line_segment(
                [screen([x as f64, 0.0]), screen([x as f64, board_size[1]])],
                Stroke::new(0.5, t.grid),
            );
        }
        for y in (0..=board_size[1] as usize).step_by(grid_step) {
            painter.line_segment(
                [screen([0.0, y as f64]), screen([board_size[0], y as f64])],
                Stroke::new(0.5, t.grid),
            );
        }
        // Pass 1 (Floorplan Underlay): translucent area fills, red KeepClear
        // hatches, and corridor lane ribbons BEFORE pads, tracks, vias,
        // silkscreen, courtyards, and part bodies so parts stay legible on top.
        self.paint_floorplan_underlay_2d(painter, view, project);
        // Far side drawings dimmed underneath; then every copper layer but
        // the active one, farthest first and dimmed by the focus mode; the
        // near assembly drawing, the through-hole pads and the active
        // layer on top at full strength; the other layers' selected and
        // highlighted copper over it; vias, holes, keepouts, then the near
        // silkscreen and courtyard (docs/pcb-realism.md, PCB 2D).
        self.paint_drawings(painter, view, &ink, far, true, |_| true);
        let order = self.paint_order();
        let floorplan_mute = self.is_floorplan();
        let looks: Vec<(CopperLayer, Look)> = order
            .iter()
            .filter_map(|l| {
                self.look(*l, near).map(|look| {
                    let look = if floorplan_mute {
                        let shade = if *l == self.layer {
                            look.shade.max(0.85)
                        } else {
                            look.shade.min(FAR_SHADE)
                        };
                        Look {
                            shade,
                            tint: Some(look.tint.unwrap_or(1.0).min(0.45)),
                        }
                    } else {
                        look
                    };
                    (*l, look)
                })
            })
            .collect();
        for (layer, look) in looks.iter().filter(|(l, _)| *l != self.layer) {
            self.paint_layer(painter, view, project, *layer, *look, false);
        }
        let assembly = |l: BoardDrawing| matches!(l, BoardDrawing::Assembly(_));
        self.paint_drawings(painter, view, &ink, near, false, assembly);
        self.paint_through_pads(painter, view, near);
        if let Some((layer, look)) = looks.iter().find(|(l, _)| *l == self.layer) {
            self.paint_layer(painter, view, project, *layer, *look, false);
        }
        for (layer, look) in looks.iter().filter(|(l, _)| *l != self.layer) {
            self.paint_layer(painter, view, project, *layer, *look, true);
        }
        self.paint_vias(painter, view, project, near);
        if let Some(error) = self.layout_copper.error() {
            // Layout draws only the plan's copper; say why there is none.
            painter.text(
                painter.clip_rect().left_top() + egui::vec2(t.space_4, t.space_4),
                Align2::LEFT_TOP,
                format!("Copper not shown: {error}"),
                type_face::semibold(t.font_label),
                t.error,
            );
        }
        if self.layers.holes {
            for pad in &self.board_pads {
                if self.pads_hidden(pad.placed.instance) {
                    continue;
                }
                let delta = self.drag_delta(pad.placed.instance);
                for hole in &pad.holes {
                    // Always outlined, so holes stay visible with every
                    // copper layer hidden.
                    let edge = if hole.plated {
                        ink.plated
                    } else {
                        ink.unplated
                    };
                    symbol_view::paint_shape(
                        painter,
                        view.view,
                        &view.shape(&hole.shape, delta),
                        Some(ink.drill),
                        Some(Stroke::new(1.0, edge)),
                    );
                }
            }
        }
        self.paint_keepouts(painter, view);
        let silk = |l: BoardDrawing| matches!(l, BoardDrawing::Silkscreen(_));
        let courtyard = |l: BoardDrawing| matches!(l, BoardDrawing::Courtyard(_));
        self.paint_drawings(painter, view, &ink, near, false, silk);
        self.paint_drawings(painter, view, &ink, near, false, courtyard);
        self.paint_courtyard_overlaps(painter, view, near);
        self.paint_not_fitted(painter, view, project);
        if self.show_airwires {
            let preview_inst = (self.tool == Tool::PinSwap)
                .then(|| {
                    self.pin_swap
                        .as_ref()
                        .filter(|s| s.preview_airwires.is_some())
                        .map(|s| s.instance)
                })
                .flatten();
            for (a, b) in self.visible_airwires() {
                if preview_inst.is_some_and(|id| a.instance == id || b.instance == id) {
                    continue;
                }
                painter.line_segment(
                    [screen(a.position), screen(b.position)],
                    Stroke::new(1.0, t.text_dim.gamma_multiply(0.65)),
                );
            }
        }
        for placement in &project.placements {
            if self.part_hidden(placement.instance) {
                continue;
            }
            let selected = self.is_selected(placement.instance);
            let mut shown = placement.clone();
            let delta = self.drag_delta(placement.instance);
            let shifted = {
                let p = shown.position_mm();
                [p[0] + delta[0], p[1] + delta[1]]
            };
            if let Ok(pos_nm) = sparksmith_core::units::PointNm::from_mm_f64_rounded(shifted) {
                shown.position = pos_nm;
            }
            let outlined = self.outlined.contains(&placement.instance);
            let labelled = self.labelled.contains(&placement.instance);
            if outlined && labelled && !selected {
                continue;
            }
            let Some(polygon) = body_polygon(project, &shown) else {
                continue;
            };
            let color = if selected {
                t.body_selected
            } else if floorplan_mute {
                t.text
            } else {
                t.text_dim
            };
            if !outlined || selected {
                let vertices = polygon.map(screen);
                for i in 0..4 {
                    painter.line_segment(
                        [vertices[i], vertices[(i + 1) % 4]],
                        Stroke::new(1.0, color),
                    );
                }
            }
            if !labelled {
                let reference = project
                    .instance(shown.instance)
                    .map(|i| i.designator.as_str())
                    .unwrap_or("?");
                let top = polygon
                    .iter()
                    .map(|p| screen(*p))
                    .fold(f32::INFINITY, |y, p| y.min(p.y));
                painter.text(
                    egui::pos2(screen(shown.position_mm()).x, top - 2.0),
                    Align2::CENTER_BOTTOM,
                    reference,
                    type_face::semibold(t.font_label),
                    color,
                );
            }
        }
        if scale > 7.0 {
            let seen = self.seen();
            for pad in &self.board_pads {
                if pad.placed.pad.number.is_empty()
                    || !seen.pad(&pad.placed)
                    || self.pads_hidden(pad.placed.instance)
                {
                    continue;
                }
                // A number shows only inside its pad: fine-pitch pads (a
                // USB-C receptacle at fit zoom) would stack their numbers
                // over each other and the designator.
                let font = FontId::proportional(t.font_small);
                let galley =
                    painter.layout_no_wrap(pad.placed.pad.number.clone(), font, t.on_accent);
                let bounds = pad.outline.bounds(0.0);
                let width = (bounds.max[0] - bounds.min[0]) as f32 * scale;
                let height = (bounds.max[1] - bounds.min[1]) as f32 * scale;
                if galley.size().x > width || t.font_small * PAD_NUMBER_CAP > height {
                    continue;
                }
                let delta = self.drag_delta(pad.placed.instance);
                let c = pad.placed.center();
                let at = screen([c[0] + delta[0], c[1] + delta[1]]);
                painter.galley(at - galley.size() / 2.0, galley, t.on_accent);
            }
        }
        self.paint_blocks(painter, view, project);
        // Pass 2 (Floorplan Overlay + Unified Top-Most Labels): crisp borders,
        // shared walls/handles, unplaced rough part ghosts, and collision-free
        // viewport-clamped labels painted AFTER placed parts and blocks.
        self.paint_floorplan_overlay_2d(painter, view, project, canvas_clear);
    }

    /// The copper of one layer as `look` has it: its fills, tracks and
    /// surface pads; with `chosen` only its selected and highlighted
    /// copper (drawn again over the active layer).
    fn paint_layer(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        layer: CopperLayer,
        look: Look,
        chosen: bool,
    ) {
        let seen = self.seen();
        if !seen.copper_layer(layer) {
            return;
        }
        if !chosen {
            self.paint_fills(painter, view, project, layer, look);
        }
        self.paint_tracks(painter, view, project, layer, look.shade, chosen);
        let Some(side) = layer.side() else {
            return;
        };
        let ink = BoardInk::get();
        for pad in &self.board_pads {
            let placed = &pad.placed;
            if placed.pad.kind.through_hole()
                || placed.layer != side
                || !seen.pad(placed)
                || self.pads_hidden(placed.instance)
            {
                continue;
            }
            let selected = self.pad_chosen(placed);
            if chosen && !selected {
                continue;
            }
            let Some(land) = self
                .layout_copper
                .land(placed.instance, placed.pad.id, layer)
            else {
                continue;
            };
            let shape = view.shape(land, self.drag_delta(placed.instance));
            symbol_view::paint_shape(
                painter,
                view.view,
                &shape,
                Some(ink.on_board(copper_color(side, selected), look.shade)),
                None,
            );
        }
    }

    /// Whether a pad is selected or on the highlighted net.
    fn pad_chosen(&self, placed: &PlacedPad) -> bool {
        (self.is_selected(placed.instance)
            && (self.instance != Some(placed.instance)
                || self.tie_group.is_none()
                || self.board_ties.group_of_pad(placed.instance, placed.pad.id) == self.tie_group))
            || placed.net.is_some_and(|n| self.net_is_highlighted(n))
    }

    /// The pads through every layer, in the active layer's colour (the
    /// near side's while it is hidden), and bare holes' keep-out lands.
    fn paint_through_pads(&self, painter: &egui::Painter, view: BoardView, near: Layer) {
        let ink = BoardInk::get();
        let colors = crate::palette::board();
        let seen = self.seen();
        let (base, layer) = if seen.copper_layer(self.layer) {
            (colors.copper_layer(self.layer), self.layer)
        } else {
            (colors.copper(near), CopperLayer::from(near))
        };
        for pad in &self.board_pads {
            let placed = &pad.placed;
            if !placed.pad.kind.through_hole()
                || !seen.pad(placed)
                || self.pads_hidden(placed.instance)
            {
                continue;
            }
            let selected = self.pad_chosen(placed);
            let delta = self.drag_delta(placed.instance);
            if placed.pad.kind == PadKind::NonPlatedHole {
                let shape = view.shape(&pad.outline, delta);
                // A bare hole has no copper: outline its keep-out land.
                let color = if selected {
                    copper_color(Layer::Top, true)
                } else {
                    ink.unplated
                };
                symbol_view::paint_shape(
                    painter,
                    view.view,
                    &shape,
                    None,
                    Some(Stroke::new(1.0, color)),
                );
                continue;
            }
            // The plan's land on the layer it is drawn in.
            let Some(land) = self
                .layout_copper
                .land(placed.instance, placed.pad.id, layer)
            else {
                continue;
            };
            let shape = view.shape(land, delta);
            let color = if selected { colors.selected } else { base };
            symbol_view::paint_shape(
                painter,
                view.view,
                &shape,
                Some(ink.on_board(color, 1.0)),
                None,
            );
        }
    }

    /// The tracks on one copper layer in its colour, `shade` of the way
    /// from the board; the selected track and the highlighted net in the
    /// selection colour (with `chosen`, only those). Each track is the
    /// board plan's stadium ([`copper_paint::LayoutCopper::track`]) in an
    /// opaque colour, so joins at any angle are seamless and overlapping
    /// copper of a layer reads as one.
    fn paint_tracks(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        layer: CopperLayer,
        shade: f32,
        chosen_only: bool,
    ) {
        if !self.seen().copper_layer(layer) {
            return;
        }
        let colors = crate::palette::board();
        let ink = BoardInk::get();
        let plain = ink.on_board(colors.copper_layer(layer), shade);
        let selected = ink.on_board(colors.selected, shade);
        for bridge in self
            .layout_copper
            .bridges
            .iter()
            .filter(|b| b.layer == layer && !self.pads_hidden(b.instance))
        {
            let group_selected = self.tie_selected(bridge.instance, bridge.group);
            let lit = self.highlighted.filter(|n| bridge.nets.contains(n));
            let chosen = group_selected || lit.is_some();
            if !chosen_only || chosen {
                let mut moved = view;
                moved.view.origin +=
                    view.screen(self.drag_delta(bridge.instance)) - view.screen([0.0, 0.0]);
                let (base, stripes) = if group_selected {
                    (selected, ink.on_board(colors.selected, shade * 0.55))
                } else if let Some(net) = lit {
                    if bridge.nets.first() == Some(&net) {
                        (selected, plain)
                    } else {
                        (plain, selected)
                    }
                } else {
                    (
                        plain,
                        ink.on_board(colors.copper_layer(layer), shade * 0.55),
                    )
                };
                bridge.mesh.paint_bridge(painter, moved, base, stripes);
            }
        }
        for track in project
            .tracks
            .iter()
            .filter(|t| t.layer == layer && !self.shoved.0.contains(&t.id))
        {
            let chosen = self.track == Some(track.id)
                || self.group.tracks.contains(&track.id)
                || self.net_is_highlighted(track.net);
            if !chosen && (chosen_only || self.track_hidden(track.id)) {
                continue;
            }
            let Some(ring) = self.layout_copper.track(track.id) else {
                continue;
            };
            painter.add(Shape::convex_polygon(
                ring.iter().map(|p| view.screen(*p)).collect(),
                if chosen { selected } else { plain },
                Stroke::NONE,
            ));
        }
    }

    fn paint_tie_points(
        &self,
        painter: &egui::Painter,
        screen: impl Fn(Point, CopperLayer) -> Option<Pos2>,
    ) {
        let stroke = Stroke::new(1.5, crate::palette::board().selected);
        for row in self.board_ties.rows().iter().filter(|r| {
            self.tie_selected(r.tie.instance, r.tie.group)
                || self
                    .highlighted
                    .is_some_and(|n| r.tie.ends.values().any(|net| *net == Some(n)))
        }) {
            let points = row
                .joins
                .iter()
                .map(|j| (j.at, j.layer))
                .chain(row.anchors.values().flat_map(|a| a.points.iter().copied()));
            for (point, layer) in points {
                if !self.seen().copper_layer(layer) {
                    continue;
                }
                if let Some(pos) = screen(point, layer) {
                    let r = 4.0;
                    painter.circle_stroke(pos, r, stroke);
                    if row.tie.state == sparksmith_core::library::tie::JumperState::Open {
                        let delta = egui::vec2(r, -r);
                        painter.line_segment([pos - delta, pos + delta], stroke);
                    }
                }
            }
        }
    }

    /// Board vias: the pad ring and the drill. A via through the active
    /// layer has its ring in that layer's colour at full strength; any
    /// other in the colour of the first shown layer it joins, dimmed as
    /// that layer is. A tented via's ring shows under a mask tint with an
    /// outline; an open via's ring is solid with a bright finished edge.
    fn paint_vias(&self, painter: &egui::Painter, view: BoardView, project: &Project, near: Layer) {
        let colors = crate::palette::board();
        let ink = BoardInk::get();
        let scale = view.view.scale;
        let seen = self.seen();
        for via in &project.vias {
            if !seen.via(via, &self.stack) || self.shoved.1.contains(&via.id) {
                continue;
            }
            let selected = self.via == Some(via.id)
                || self.group.vias.contains(&via.id)
                || self.net_is_highlighted(via.net);
            if !selected && self.via_hidden(via.id) {
                continue;
            }
            let joins = |l: CopperLayer| seen.copper_layer(l) && via.on(l, &self.stack);
            let shown = if joins(self.layer) {
                self.layer
            } else {
                self.stack
                    .iter()
                    .copied()
                    .find(|l| joins(*l))
                    .unwrap_or(CopperLayer::from(near))
            };
            let (ring, share) = if selected {
                (colors.selected, 1.0)
            } else if shown == self.layer {
                (colors.copper_layer(self.layer), 1.0)
            } else {
                let share = self.look(shown, near).map_or(1.0, |l| l.shade);
                (colors.copper_layer(shown), share)
            };
            // The plan's ring on the layer it is drawn in.
            let Some((center, radius)) = self
                .layout_copper
                .via_ring(via.id, shown)
                .or_else(|| self.layout_copper.via_extent(via.id))
            else {
                continue;
            };
            let center = match self.via_drag {
                Some((id, from, _, to)) if id == via.id => {
                    [center[0] + to[0] - from[0], center[1] + to[1] - from[1]]
                }
                _ => center,
            };
            let at = view.screen(center);
            let outer = (radius as f32 * scale).max(2.5);
            let drill = (via.drill_mm() as f32 * scale / 2.0)
                .max(1.0)
                .min(outer - 0.5);
            if via.is_tented_on(near) {
                painter.circle(
                    at,
                    outer,
                    ink.on_board(ring, TENTED_SHADE * share),
                    Stroke::new(1.0, ink.on_board(ring, share)),
                );
            } else {
                painter.circle(
                    at,
                    outer,
                    ink.on_board(ring, share),
                    Stroke::new(1.0, ink.unplated),
                );
            }
            if via.fill.is_none() {
                painter.circle(at, drill, ink.drill, Stroke::new(0.75, ink.plated));
            } else {
                // Copper over the hole, with a cross.
                let copper = ink.on_board(ring, share);
                painter.circle(at, drill, copper, Stroke::new(0.75, ink.plated));
                let d = drill * std::f32::consts::FRAC_1_SQRT_2;
                let stroke = Stroke::new(0.75, ink.drill);
                for (x, y) in [(d, d), (d, -d)] {
                    let half = egui::vec2(x, y);
                    painter.line_segment([at - half, at + half], stroke);
                }
            }
        }
    }

    /// A cross over each part the active assembly variant leaves off,
    /// corner to corner of its courtyard (else its body outline); its
    /// drawings are dimmed ([`Self::paint_drawings`]). Copper is the same
    /// on every variant.
    fn paint_not_fitted(&self, painter: &egui::Painter, view: BoardView, project: &Project) {
        let stroke = Stroke::new(1.5, Tokens::get().text_dim);
        for placement in project
            .placements
            .iter()
            .filter(|p| self.not_fitted.contains(&p.instance) && !self.part_hidden(p.instance))
        {
            let Some(corners) = self.cross_corners(project, placement) else {
                continue;
            };
            let [a, b, c, d] = corners.map(|p| view.screen(p));
            painter.line_segment([a, c], stroke);
            painter.line_segment([b, d], stroke);
        }
    }

    /// The corners a not-fitted part's cross joins, at its drag preview:
    /// the box of its closed courtyard outlines, else its body outline.
    fn cross_corners(&self, project: &Project, placement: &Placement) -> Option<[Point; 4]> {
        let delta = self.drag_delta(placement.instance);
        let courtyard = self
            .graphics
            .iter()
            .filter(|g| {
                g.instance() == Some(placement.instance)
                    && matches!(g.layer, BoardDrawing::Courtyard(_))
            })
            .filter_map(|g| match &g.item {
                PlacedItem::Shape { shape, .. } if shape.is_closed() => Some(shape.bounds(0.0)),
                _ => None,
            })
            .reduce(|a, b| a.union(b));
        let corners = match courtyard {
            Some(b) => [b.min, [b.max[0], b.min[1]], b.max, [b.min[0], b.max[1]]],
            None => body_polygon(project, placement)?,
        };
        Some(corners.map(|p| [p[0] + delta[0], p[1] + delta[1]]))
    }

    /// The courtyards of parts a `board.courtyard_overlap` finding names,
    /// tinted on the near side so the overlap reads darker where they
    /// cross.
    fn paint_courtyard_overlaps(&self, painter: &egui::Painter, view: BoardView, side: Layer) {
        let pairs = self.courtyard_overlaps();
        if pairs.is_empty() || !self.layers.courtyard {
            return;
        }
        let error = Tokens::get().error;
        for graphic in &self.graphics {
            let BoardDrawing::Courtyard(layer) = graphic.layer else {
                continue;
            };
            let Some(instance) = graphic.instance() else {
                continue;
            };
            if layer != side || !pairs.iter().any(|(a, b)| *a == instance || *b == instance) {
                continue;
            }
            if let PlacedItem::Shape { shape, .. } = &graphic.item
                && shape.is_closed()
            {
                let delta = self.drag_delta(instance);
                symbol_view::paint_shape(
                    painter,
                    view.view,
                    &view.shape(shape, delta),
                    Some(error.gamma_multiply(0.22)),
                    Some(Stroke::new(1.5, error)),
                );
            }
        }
    }

    /// Silkscreen, assembly and courtyard drawings on one side; the far
    /// side is dimmed.
    fn paint_drawings(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        ink: &BoardInk,
        side: Layer,
        dim: bool,
        layers: impl Fn(BoardDrawing) -> bool,
    ) {
        let selected_ink = Tokens::get().body_selected;
        for graphic in &self.graphics {
            let instance = graphic.instance();
            if drawing_side(graphic.layer) != side
                || !layers(graphic.layer)
                || !self.layers.drawing(graphic.layer)
                || instance.is_some_and(|i| self.part_hidden(i))
            {
                continue;
            }
            let selected = match graphic.owner {
                layout::GraphicOwner::Part { instance, .. } => self.is_selected(instance),
                layout::GraphicOwner::BoardText { id } => self.board_text == Some(id),
            };
            let mut color = if selected {
                selected_ink
            } else {
                match graphic.layer {
                    BoardDrawing::Silkscreen(_) => ink.silkscreen,
                    BoardDrawing::Courtyard(_) => ink.courtyard,
                    BoardDrawing::Assembly(_) => ink.assembly,
                }
            };
            if dim {
                color = ink.on_board(color, FAR_SHADE);
            }
            if instance.is_some_and(|i| self.not_fitted.contains(&i)) {
                color = ink.on_board(color, NOT_FITTED_SHADE);
            }
            let delta = match &self.legend_drag {
                Some(drag) if drag.matches(graphic.owner) => drag.board_delta(),
                _ => instance.map_or([0.0, 0.0], |i| self.drag_delta(i)),
            };
            match &graphic.item {
                PlacedItem::Shape {
                    shape,
                    width,
                    filled,
                } => {
                    let stroke = Stroke::new((*width as f32 * view.view.scale).max(1.0), color);
                    if matches!(graphic.layer, BoardDrawing::Courtyard(_)) && !*filled {
                        symbol_view::paint_dashed(
                            painter,
                            view.view,
                            &view.shape(shape, delta),
                            stroke,
                            6.0,
                            4.0,
                        );
                        continue;
                    }
                    symbol_view::paint_shape(
                        painter,
                        view.view,
                        &view.shape(shape, delta),
                        filled.then_some(color),
                        Some(stroke),
                    );
                }
                PlacedItem::Text(text) => {
                    symbol_view::paint_text(painter, view.view, &view.text(text, delta), color);
                }
            }
        }
    }
}

/// Theme colours of the non-copper board layers in Layout.
struct BoardInk {
    silkscreen: Color32,
    courtyard: Color32,
    assembly: Color32,
    /// Drilled holes: the canvas seen through the board.
    drill: Color32,
    unplated: Color32,
    /// A plated barrel's edge.
    plated: Color32,
    /// The bare board, opaque: copper colours are mixed over it.
    board: Color32,
}

/// A tented via's ring under its mask.
const TENTED_SHADE: f32 = 0.55;

/// A pad number's digit height as a share of its font size: the number
/// shows when the pad is at least this tall on screen.
const PAD_NUMBER_CAP: f32 = 0.7;

/// `top` (premultiplied, maybe translucent) composited over opaque `under`.
fn over(under: Color32, top: Color32) -> Color32 {
    let keep = 1.0 - f32::from(top.a()) / 255.0;
    let mix = |t: u8, u: u8| {
        (f32::from(t) + f32::from(u) * keep)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        mix(top.r(), under.r()),
        mix(top.g(), under.g()),
        mix(top.b(), under.b()),
    )
}

/// The opaque colour `share` of the way from `under` to `color`.
fn mixed(under: Color32, color: Color32, share: f32) -> Color32 {
    let color = over(under, color);
    let share = share.clamp(0.0, 1.0);
    let mix = |c: u8, u: u8| {
        (f32::from(u) + (f32::from(c) - f32::from(u)) * share)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        mix(color.r(), under.r()),
        mix(color.g(), under.g()),
        mix(color.b(), under.b()),
    )
}

/// The outline of a round-capped stroke from `a` to `b` of `radius`
/// points, in screen space: each cap's chords stay within a quarter point
/// of the true arc. A zero-length stroke is a disc.
fn capsule(a: Pos2, b: Pos2, radius: f32) -> Vec<Pos2> {
    let radius = radius.max(0.5);
    let d = b - a;
    let length = d.length();
    let u = if length > 1e-4 {
        d / length
    } else {
        egui::vec2(1.0, 0.0)
    };
    // Chord error r·(1 − cos(step / 2)) ≤ ¼ point.
    let step = (1.0 - (0.25 / radius).min(1.0)).acos() * 2.0;
    let chords = (std::f32::consts::PI / step.max(1e-3))
        .ceil()
        .clamp(2.0, 64.0) as usize;
    let mut out = Vec::with_capacity(2 * chords + 2);
    for (center, toward) in [(b, u), (a, -u)] {
        let side = egui::vec2(-toward.y, toward.x);
        for k in 0..=chords {
            let angle = std::f32::consts::PI * (k as f32 / chords as f32 - 0.5);
            let (s, c) = angle.sin_cos();
            out.push(center + (toward * c + side * s) * radius);
        }
    }
    out
}

impl BoardInk {
    /// `color`, `share` of the way from the bare board, opaque: copper (or
    /// a far-side drawing) of one layer reads as one colour where its
    /// items overlap, instead of darkening as translucent layers would.
    fn on_board(&self, color: Color32, share: f32) -> Color32 {
        mixed(self.board, color, share)
    }

    fn get() -> Self {
        let t = Tokens::get();
        let dark = theme::is_dark();
        Self {
            board: over(t.viewport_bottom, t.panel.gamma_multiply(0.35)),
            silkscreen: if dark {
                Color32::from_rgb(232, 232, 224)
            } else {
                Color32::from_rgb(70, 70, 76)
            },
            courtyard: if dark {
                Color32::from_rgb(206, 120, 214)
            } else {
                Color32::from_rgb(150, 50, 160)
            },
            assembly: t.text_dim,
            drill: t.viewport_bottom,
            unplated: t.text,
            plated: t.text_dim,
        }
    }
}

/// Same layer colours as the 3D model.
fn copper_color(layer: Layer, selected: bool) -> Color32 {
    let colors = crate::palette::board();
    if selected {
        colors.selected
    } else {
        colors.copper(layer)
    }
}
fn opposite(layer: Layer) -> Layer {
    if layer == Layer::Top {
        Layer::Bottom
    } else {
        Layer::Top
    }
}
/// The board sides by their names.
/// The silkscreen designator the Designator section edits.
fn target_text(project: &Project, instance: Id) -> Option<sparksmith_core::ids::GraphicId> {
    sparksmith_core::instances::text::target(project, instance, None).ok()
}

fn layer_options() -> [(Layer, String); 2] {
    [(Layer::Top, "Top"), (Layer::Bottom, "Bottom")].map(|(layer, name)| (layer, name.to_owned()))
}
/// A net picker's choices: `none` (no net, or the tool's default), then
/// every net as [`sparksmith_core::nets::described`] names it.
fn net_options(project: &Project, none: &str) -> Vec<(Option<Id>, String)> {
    let nets = sparksmith_core::schematic::nets(project);
    let mut options = Vec::with_capacity(nets.len() + 1);
    options.push((None, none.to_owned()));
    options.extend(
        nets.iter()
            .map(|net| (Some(net.id), sparksmith_core::nets::described(project, net))),
    );
    options
}
/// The copper layers of `stack` (top to bottom) by their names.
fn copper_options(stack: &[CopperLayer]) -> Vec<(CopperLayer, String)> {
    stack.iter().map(|layer| (*layer, layer.name())).collect()
}
/// Board millimetres to the canvas `rect`: the board fitted with a 50 px
/// margin and centred, times `zoom`, moved by `pan`.
fn board_view(rect: Rect, board: Point, zoom: f32, pan: Vec2, from_bottom: bool) -> BoardView {
    let scale = fit_scale(rect, board) * zoom;
    let centring = egui::vec2(-board[0] as f32, board[1] as f32) * 0.5;
    let origin = fit_area(rect).center() + pan + centring * scale;
    BoardView::new(View { origin, scale }, board[0], from_bottom)
}

/// The part of the canvas `rect` a fitted board is centred in: above the
/// navigation bar's band, so the bar never covers the board or a label at
/// its bottom edge.
fn fit_area(rect: Rect) -> Rect {
    let band = kit::navigation_band().min(rect.height() / 4.0);
    Rect::from_min_max(rect.min, egui::pos2(rect.max.x, rect.max.y - band))
}

fn fit_scale(rect: Rect, board: Point) -> f32 {
    let rect = fit_area(rect);
    ((rect.width() - 100.0).max(20.0) / board[0] as f32)
        .min((rect.height() - 100.0).max(20.0) / board[1] as f32)
}

/// The pan that keeps the board point under `pointer` in place while the
/// zoom changes from `before` to `after`. The bottom view's flip is fixed
/// in board space, so it needs no special case.
fn zoom_pan(rect: Rect, board: Point, before: f32, after: f32, pan: Vec2, pointer: Pos2) -> Vec2 {
    let fit = fit_scale(rect, board);
    let centring = egui::vec2(-board[0] as f32, board[1] as f32) * 0.5;
    let (from, to) = (fit * before, fit * after);
    let centre = fit_area(rect).center();
    let origin = centre + pan + centring * from;
    let moved = pointer - (pointer - origin) * (to / from);
    moved - centre - centring * to
}

fn snap(p: Point) -> Point {
    p.map(|v| (v * 2.0).round() / 2.0)
}
/// The package envelope of a placement on the board: the footprint's
/// [`envelope_outline`](sparksmith_core::library::FootprintDefinition::envelope_outline)
/// through the placement transform, the frame the Component editor draws.
/// An (instance, track, net) selection, as `PcbEditor::set_selection` takes.
type Selection = (Option<Id>, Option<Id>, Option<Id>);

/// Every part `refs` names, directly or through a pad, unit, property or
/// terminal, in order and with repeats.
fn located_parts(refs: &[ObjectRef]) -> impl Iterator<Item = Id> + '_ {
    refs.iter().filter_map(|o| match o {
        ObjectRef::Instance { id }
        | ObjectRef::Pad { instance: id, .. }
        | ObjectRef::PadVia { instance: id, .. }
        | ObjectRef::Unit { instance: id, .. }
        | ObjectRef::Property { instance: id, .. } => Some(*id),
        ObjectRef::Terminal { endpoint } => Some(endpoint.instance),
        _ => None,
    })
}

/// The object a finding row locates: the first part (directly, or through
/// a pad or terminal) it names, else its first track, else its first net.
fn locate(objects: &[sparksmith_core::diagnostics::ObjectRef]) -> Option<Selection> {
    use sparksmith_core::diagnostics::ObjectRef;
    let instance = located_parts(objects).next();
    let track = || {
        objects.iter().find_map(|o| match o {
            ObjectRef::Track { id } => Some(*id),
            _ => None,
        })
    };
    let net = || {
        objects.iter().find_map(|o| match o {
            ObjectRef::Net { id } => Some(*id),
            _ => None,
        })
    };
    match (instance, track()) {
        (Some(id), _) => Some((Some(id), None, None)),
        (None, Some(track)) => Some((None, Some(track), net())),
        (None, None) => net().map(|net| (None, None, Some(net))),
    }
}

/// What the Layout canvas and its cards mark from the report of every
/// issue.
#[derive(Debug, Default)]
struct Markers {
    /// The two parts of each courtyard overlap.
    overlaps: Vec<(Id, Id)>,
    /// Every pad an unrouted finding names.
    unrouted: std::collections::BTreeSet<(Id, sparksmith_core::PadId)>,
}

impl Markers {
    fn of(report: &sparksmith_core::issues::IssueReport) -> Self {
        use sparksmith_core::diagnostics::ObjectRef;
        let mut markers = Self::default();
        for f in report
            .rows
            .iter()
            .flat_map(|row| std::iter::once(&row.finding).chain(&row.also))
        {
            if f.code == layout::courtyard::COURTYARD_OVERLAP {
                let mut parts = f.objects.iter().filter_map(|o| match o {
                    ObjectRef::Instance { id } => Some(*id),
                    _ => None,
                });
                if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                    markers.overlaps.push((a, b));
                }
            } else if f.code == "board.unrouted" {
                markers
                    .unrouted
                    .extend(f.objects.iter().filter_map(|o| match *o {
                        ObjectRef::Pad { instance, pad } => Some((instance, pad)),
                        _ => None,
                    }));
            }
        }
        markers
    }
}

/// The Board issues on `inspected` and the words after their counts ("on
/// R13"), from `project.issues`. The board card counts the whole board.
fn issue_slot_of(
    engine: &Engine,
    whole: &sparksmith_core::issues::IssueReport,
    inspected: Inspected,
) -> Option<IssueSlot> {
    let project = engine.project();
    let designator = |id: Id| {
        project
            .instance(id)
            .map_or_else(String::new, |i| i.designator.clone())
    };
    let (scope, label) = match inspected {
        Inspected::Review => return None,
        Inspected::Board => (
            IssueScope::Area {
                area: IssueArea::Board,
            },
            "on this board".to_owned(),
        ),
        Inspected::Placement(id) | Inspected::Unplaced(id) => (
            IssueScope::Selection {
                objects: vec![ObjectRef::Instance { id }],
            },
            format!("on {}", designator(id)),
        ),
        Inspected::Track(id) => (
            IssueScope::Selection {
                objects: vec![ObjectRef::Track { id }],
            },
            "on this track".to_owned(),
        ),
        Inspected::Via(id) => (
            IssueScope::Selection {
                objects: vec![ObjectRef::Via { id }],
            },
            "on this via".to_owned(),
        ),
        Inspected::Hole(id) => (
            IssueScope::Selection {
                objects: vec![ObjectRef::BoardFeature { feature: id.0 }],
            },
            "on this mounting hole".to_owned(),
        ),
        Inspected::BoardText(id) => (
            IssueScope::Selection {
                objects: vec![ObjectRef::BoardText { id }],
            },
            "on this text".to_owned(),
        ),
        // Findings do not name fills yet: the slot stays empty.
        Inspected::Fill(_) => return None,
        // A group's and a block's findings are on their objects' own cards.
        Inspected::Group | Inspected::Block(_) => return None,
        // Findings name the copper in a keepout, not the keepout.
        Inspected::Keepout(_) => return None,
    };
    let report = whole.scoped(&scope, project);
    let mut counts = sparksmith_core::issues::IssueCounts::default();
    for row in report.rows.iter().filter(|r| r.area == IssueArea::Board) {
        let slot = match row.severity {
            sparksmith_core::issues::Severity::Error => &mut counts.error,
            sparksmith_core::issues::Severity::Warning => &mut counts.warning,
            sparksmith_core::issues::Severity::ToDo => &mut counts.to_do,
            sparksmith_core::issues::Severity::Info => &mut counts.info,
        };
        *slot = slot.saturating_add(1);
    }
    Some(IssueSlot {
        counts,
        label,
        whole: inspected == Inspected::Board,
    })
}

/// Whether the widget with keyboard focus lies inside `rect` (one card
/// row), so the row's edit is still in progress.
fn focus_within(ui: &Ui, rect: Rect) -> bool {
    ui.memory(|m| m.focused())
        .and_then(|id| ui.ctx().read_response(id))
        .is_some_and(|r| rect.expand(1.0).contains_rect(r.rect))
}

/// The board-space bounds of the objects `refs` names, for framing: a
/// part's package envelope, a pad's outline, a track and every pad and
/// track of a net. `None` when none is on the board.
fn bounds_of(editor: &PcbEditor, project: &Project, refs: &[ObjectRef]) -> Option<[Point; 2]> {
    let mut points: Vec<Point> = Vec::new();
    let pads_where = |keep: &dyn Fn(&PlacedPad) -> bool, points: &mut Vec<Point>| {
        for pad in editor.board_pads.iter().filter(|b| keep(&b.placed)) {
            points.extend(pad.outline.flatten(0.05));
        }
    };
    for object in refs {
        match *object {
            ObjectRef::Instance { id }
            | ObjectRef::Unit { instance: id, .. }
            | ObjectRef::Property { instance: id, .. } => {
                if let Some(placement) = project.placements.iter().find(|p| p.instance == id) {
                    match body_polygon(project, placement) {
                        Some(polygon) => points.extend(polygon),
                        None => points.push(placement.position_mm()),
                    }
                }
            }
            ObjectRef::Terminal { endpoint } => {
                pads_where(&|p| p.terminal == Some(endpoint), &mut points)
            }
            ObjectRef::Pad { instance, pad } => {
                pads_where(&|p| p.instance == instance && p.pad.id == pad, &mut points)
            }
            ObjectRef::Track { id } => {
                if let Some(ring) = editor.layout_copper.track(id) {
                    points.extend_from_slice(ring);
                }
            }
            ObjectRef::Net { id } => {
                pads_where(&|p| p.net == Some(id), &mut points);
                for track in project.tracks.iter().filter(|t| t.net == id) {
                    points.extend_from_slice(
                        editor.layout_copper.track(track.id).unwrap_or_default(),
                    );
                }
            }
            ObjectRef::Fill { id } => {
                if let Some(fill) = project.fill(id) {
                    points.extend(fill_paint::outline_ring(&fill.outline));
                }
            }
            ObjectRef::Via { id } => {
                if let Some(([x, y], r)) = editor.layout_copper.via_extent(id) {
                    points.extend([[x - r, y - r], [x + r, y + r]]);
                }
            }
            ObjectRef::BoardText { id } => {
                if let Some(text) = project.board_text(id)
                    && let PlacedItem::Text(placed) = layout::board_text_graphic(text).item
                {
                    let b = placed.bounds(TextMetric::default());
                    points.extend([b.min, b.max]);
                }
            }
            _ => {}
        }
    }
    let first = *points.first()?;
    Some(points.iter().fold([first, first], |[lo, hi], p| {
        [
            [lo[0].min(p[0]), lo[1].min(p[1])],
            [hi[0].max(p[0]), hi[1].max(p[1])],
        ]
    }))
}

/// The furthest a Locate zooms in, as a multiple of the fitted board, so
/// small parts keep their neighbours and readable designators in view.
const LOCATE_MAX_ZOOM: f32 = 4.0;

/// The margin a Locate keeps around the located objects, in millimetres.
const LOCATE_MARGIN_MM: f64 = 2.0;

/// The zoom and pan that frame `bounds` in the canvas `rect`: centred, the
/// bounds plus a margin filling about two thirds of the canvas, never
/// zoomed out past the fitted board nor in past [`LOCATE_MAX_ZOOM`].
/// The zoom and pan that show `bounds` whole, at most at the board's fit
/// and as far out as the zoom range allows, centred above the navigation
/// bar's band, like the fitted board.
fn overview(rect: Rect, board: Point, bounds: [Point; 2], from_bottom: bool) -> (f32, Vec2) {
    let fit = fit_scale(rect, board);
    let size = [
        (bounds[1][0] - bounds[0][0]).max(1.0) as f32,
        (bounds[1][1] - bounds[0][1]).max(1.0) as f32,
    ];
    let area = fit_area(rect);
    let wanted = (area.width() / size[0]).min(area.height() / size[1]) * 0.9;
    let zoom = (wanted / fit).clamp(*ZOOM_RANGE.start(), 1.0);
    let centre = [
        (bounds[0][0] + bounds[1][0]) / 2.0,
        (bounds[0][1] + bounds[1][1]) / 2.0,
    ];
    let unpanned = board_view(rect, board, zoom, Vec2::ZERO, from_bottom);
    (zoom, area.center() - unpanned.screen(centre))
}

fn frame_view(rect: Rect, board: Point, bounds: [Point; 2], from_bottom: bool) -> (f32, Vec2) {
    let fit = fit_scale(rect, board);
    let size = [
        (bounds[1][0] - bounds[0][0] + 2.0 * LOCATE_MARGIN_MM).max(1.0) as f32,
        (bounds[1][1] - bounds[0][1] + 2.0 * LOCATE_MARGIN_MM).max(1.0) as f32,
    ];
    let wanted = (rect.width() / (1.5 * size[0])).min(rect.height() / (1.5 * size[1]));
    let zoom = (wanted / fit).clamp(1.0, LOCATE_MAX_ZOOM.min(*ZOOM_RANGE.end()));
    let centre = [
        (bounds[0][0] + bounds[1][0]) / 2.0,
        (bounds[0][1] + bounds[1][1]) / 2.0,
    ];
    let unpanned = board_view(rect, board, zoom, Vec2::ZERO, from_bottom);
    (zoom, rect.center() - unpanned.screen(centre))
}

impl crate::issues::Locate for PcbEditor {
    /// Select the parts and copper in `refs` and frame them on the next Layout
    /// frame; the board ref frames the whole board. Selection and camera
    /// only: the tool, document and geometry stay as they are.
    fn locate(&mut self, engine: &Engine, refs: &[ObjectRef]) -> bool {
        self.sync(engine);
        let project = engine.project();
        let mut group = Group::default();
        for object in refs {
            match *object {
                ObjectRef::Track { id } if project.tracks.iter().any(|t| t.id == id) => {
                    group.tracks.insert(id);
                }
                ObjectRef::Via { id } if project.via(id).is_some() => {
                    group.vias.insert(id);
                }
                ObjectRef::Fill { id } if project.fill(id).is_some() => {
                    group.fills.insert(id);
                }
                _ => {}
            }
        }
        // The same mixed board selection as a box selection or a 3D pick.
        if !group.is_empty() {
            group
                .parts
                .extend(located_parts(refs).filter(|id| project.instance(*id).is_some()));
            self.set_group(group, project);
            if let Some(net) = refs.iter().find_map(|o| match *o {
                ObjectRef::Net { id } if project.net(id).is_some() => Some(id),
                _ => None,
            }) {
                self.net = Some(net);
                self.highlighted = Some(net);
            }
            self.frame_request = bounds_of(self, project, refs);
            return true;
        }
        // A board text's finding selects and frames the text.
        if let Some(id) = refs.iter().find_map(|o| match *o {
            ObjectRef::BoardText { id } if project.board_text(id).is_some() => Some(id),
            _ => None,
        }) {
            self.select_board_text(id);
            self.frame_request = bounds_of(self, project, refs);
            return true;
        }
        let Some((instance, track, net)) = locate(refs) else {
            if refs.contains(&ObjectRef::Board) {
                self.set_selection(None, None, None);
                self.frame_request = Some([[0.0, 0.0], project.board_size_mm()]);
                return true;
            }
            // A mounting hole or board slot frames that hole; a side's
            // finding frames the board.
            let feature = layout::physical::board_holes(project)
                .into_iter()
                .find(|h| refs.contains(&h.object()))
                .and_then(|h| Some((h.owner, h.feature.ring().bounds?)));
            if let Some((owner, b)) = feature {
                self.set_selection(None, None, None);
                if let layout::physical::HoleOwner::MountingHole(id) = owner {
                    self.hole = Some(id);
                }
                let margin = 2.0;
                self.frame_request = Some([
                    [b.min[0] - margin, b.min[1] - margin],
                    [b.max[0] + margin, b.max[1] + margin],
                ]);
                return true;
            }
            if refs.iter().any(|o| {
                matches!(
                    o,
                    ObjectRef::BoardFeature { .. } | ObjectRef::BoardSide { .. }
                )
            }) {
                self.set_selection(None, None, None);
                self.frame_request = Some([[0.0, 0.0], project.board_size_mm()]);
                return true;
            }
            return false;
        };
        let exists = instance.is_some_and(|id| project.instance(id).is_some())
            || track.is_some_and(|id| project.tracks.iter().any(|t| t.id == id))
            || (instance.is_none()
                && track.is_none()
                && net.is_some_and(|id| project.net(id).is_some()));
        if !exists {
            return false;
        }
        self.set_selection(instance, track, net);
        if instance.is_some() {
            let mut seen: BTreeSet<Id> = instance.into_iter().collect();
            self.also = located_parts(refs)
                .filter(|id| project.instance(*id).is_some() && seen.insert(*id))
                .collect();
        }
        self.frame_request = bounds_of(self, project, refs);
        true
    }
}

/// A part's drawings' share of their colour over the board while the
/// active assembly variant leaves it off.
const NOT_FITTED_SHADE: f32 = 0.45;

/// A pill hugging `text`, top-centre of `rect` in pill row `row` (0 the
/// top).
fn pill_at(ui: &mut Ui, rect: Rect, row: usize, text: &str) -> kit::PillResponse {
    let t = Tokens::get();
    let text_width = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(t.font_label), t.text)
        .size()
        .x;
    let width = (text_width + 3.0 * t.control_height).min(rect.width());
    let pitch = t.control_height + t.space_8 + t.space_4;
    let area = Rect::from_min_size(
        rect.center_top() + egui::vec2(-width / 2.0, t.space_8 + pitch * row as f32),
        egui::vec2(width, t.control_height + t.space_8),
    );
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
    kit::pill(&mut child, None, text)
}

/// A part's outline on the board: the one align and distribute line up.
fn body_polygon(project: &Project, placement: &Placement) -> Option<[Point; 4]> {
    layout::part_envelope(project, placement)
}

#[cfg(test)]
mod tests {
    use super::board_card::fabrication_edit;
    use super::*;
    use crate::schematic_editor::{mdeg, nm, pt};
    use sparksmith_core::layout::RouteRequest;
    use sparksmith_core::{Fabrication, MaskColour, Query, QueryResult};

    fn ids(engine: &Engine) -> (Id, Id) {
        let id = |d| {
            engine
                .project()
                .instance_by_designator(d)
                .map_or(0, |i| i.id)
        };
        (id("R1"), id("R2"))
    }

    fn routed_board() -> sparksmith_core::Result<Engine> {
        let mut engine = Engine::demo()?;
        let net = engine
            .project()
            .net_of(sparksmith_core::Endpoint {
                instance: ids(&engine).0,
                terminal: sparksmith_core::TerminalId(2),
            })
            .map(|n| n.id)
            .ok_or_else(|| sparksmith_core::Error::NotFound("demo net".into()))?;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start: [9.2, 8.0],
                    end: [14.8, 8.0],
                    width: 0.3,
                    layer: Layer::Top.into(),
                },
            }),
        )?;
        Ok(engine)
    }

    /// A route's net highlight is temporary: it ends with the route (Select,
    /// Update PCB), while a highlight the user turned on stays.
    #[test]
    fn a_routes_net_highlight_ends_with_the_route() -> sparksmith_core::Result<()> {
        let engine = Engine::demo()?;
        let mut editor = PcbEditor::default();
        editor.on_tool("route", &engine);
        editor.route_highlight(Some(26));
        assert_eq!(editor.highlighted_net(), Some(26));
        editor.on_tool("select", &engine);
        assert_eq!(editor.highlighted_net(), None, "the route's highlight ends");
        editor.set_selection(None, None, Some(7));
        editor.on_tool("route", &engine);
        editor.route_highlight(Some(7));
        editor.on_tool("update", &engine);
        assert_eq!(
            editor.highlighted_net(),
            Some(7),
            "the user's highlight stays"
        );
        Ok(())
    }

    /// Demo run item 7: Update PCB's review shows in Layout, where the
    /// staged parts are drawn beside the board, even when asked from 3D.
    #[test]
    fn update_pcb_reviews_in_layout() -> sparksmith_core::Result<()> {
        let mut engine = Engine::demo()?;
        let first = engine.project().instances[0].clone();
        engine.apply(
            engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R9".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, 0.0])),
                    physical: first.physical,
                },
            )),
        )?;
        let mut editor = PcbEditor::default();
        editor.set_3d(true);
        editor.on_tool("update", &engine);
        assert!(editor.reviewing());
        assert!(!editor.is_3d(), "the review opened in 3D");
        Ok(())
    }

    #[test]
    fn drag_reconnects_airwires_live_and_cancel_preserves_document_and_history()
    -> sparksmith_core::Result<()> {
        let mut engine = routed_board()?;
        let (_, r2) = ids(&engine);
        // A locked track stays when its part moves, so the drag opens an
        // airwire (an unlocked one is carried: see below).
        let track = engine.project().tracks[0].id;
        let lock = |locked| {
            Operation::Layout(LayoutCommand::LockObjects {
                objects: sparksmith_core::layout::several::Objects {
                    tracks: vec![track],
                    ..Default::default()
                },
                locked,
            })
        };
        engine.apply(engine.revision(), lock(true))?;
        let original = engine.project().clone();
        let revision = engine.revision();
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        assert!(editor.visible_airwires().is_empty());
        let placement = engine
            .project()
            .placements
            .iter()
            .find(|p| p.instance == r2)
            .cloned()
            .ok_or_else(|| sparksmith_core::Error::Invalid("fixture placement missing".into()))?;
        editor.drag = Some((placement.clone(), placement.position_mm()));
        editor.drag_position = Some([20.0, 13.0]);
        editor.refresh_drag_airwires(&engine);
        let first = editor.visible_airwires().to_vec();
        assert_eq!(first.len(), 1);
        let moved = [&first[0].0, &first[0].1]
            .into_iter()
            .find(|pad| pad.instance == r2)
            .ok_or_else(|| sparksmith_core::Error::Invalid("drag endpoint missing".into()))?;
        // R2's pad 1 sits 0.8 mm left of its origin.
        assert!((moved.position[0] - 19.2).abs() < 1e-9);
        assert_eq!(moved.position[1], 13.0);
        editor.drag_position = Some([22.0, 15.0]);
        editor.refresh_drag_airwires(&engine);
        let final_preview = editor.visible_airwires().to_vec();
        assert_ne!(first, final_preview);
        assert_eq!(engine.project(), &original);
        assert_eq!(engine.revision(), revision);
        editor.cancel_drag();
        assert!(editor.visible_airwires().is_empty());
        assert_eq!(engine.project(), &original);
        assert_eq!(engine.revision(), revision);

        engine.apply(
            revision,
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance: r2,
                    position: [22.0, 15.0],
                    rotation_deg: placement.rotation_deg(),
                    layer: placement.layer,
                }],
                copper: None,
            }),
        )?;
        editor.sync(&engine);
        assert_eq!(editor.visible_airwires(), final_preview);
        assert_eq!(engine.revision(), revision + 1);
        engine.undo()?;
        editor.sync(&engine);
        assert!(editor.visible_airwires().is_empty());
        assert_eq!(engine.project(), &original);

        // Unlocked, the track follows the dragged part: no airwire opens,
        // in the preview as on the moved board.
        engine.apply(engine.revision(), lock(false))?;
        editor.sync(&engine);
        editor.drag = Some((placement.clone(), placement.position_mm()));
        editor.drag_position = Some([22.0, 15.0]);
        editor.refresh_drag_airwires(&engine);
        assert!(editor.visible_airwires().is_empty());
        editor.cancel_drag();
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance: r2,
                    position: [22.0, 15.0],
                    rotation_deg: placement.rotation_deg(),
                    layer: placement.layer,
                }],
                copper: None,
            }),
        )?;
        editor.sync(&engine);
        assert!(editor.visible_airwires().is_empty());
        Ok(())
    }

    fn frame(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<Operation>) {
        let mut command = None;
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(700.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                command = editor.subject_slot(ui, engine).output;
                // The app reads the origin in the same frame (`App::apply`).
                let mark = refusal::take_mark(ui.ctx());
                let action = refusal::take_action(ui.ctx());
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::unique("test-mark"), mark);
                    d.insert_temp(egui::Id::unique("test-action"), action);
                });
            },
        );
        (output, command)
    }

    fn text_position(shape: &Shape, label: &str) -> Option<Pos2> {
        match shape {
            Shape::Text(text) if text.galley.job.text == label => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            Shape::Vec(shapes) => shapes.iter().find_map(|shape| text_position(shape, label)),
            _ => None,
        }
    }

    fn click(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        label: &str,
    ) -> Result<Option<Operation>, Box<dyn std::error::Error>> {
        let (output, _) = frame(editor, engine, ctx, vec![]);
        let point = output
            .shapes
            .iter()
            .find_map(|shape| text_position(&shape.shape, label))
            .ok_or_else(|| format!("missing button {label} in {:?}", painted(&output).texts))?;
        frame(
            editor,
            engine,
            ctx,
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        Ok(frame(
            editor,
            engine,
            ctx,
            vec![egui::Event::PointerButton {
                pos: point,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
        .1)
    }

    /// Board setup… opens the docked dialog; choosing a mask colour and OK
    /// issue `layout.set_fabrication` with the other attributes kept; the
    /// engine applies it as one undo step and the rebuilt 3D layers take
    /// the look. The dialog closes once the document has moved on.
    #[test]
    fn board_setup_dialog_issues_set_fabrication() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        assert!(fabrication_edit(Fabrication::default(), Fabrication::default()).is_none());
        // The Board card shows the finish in one line, not the form.
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(
            painted(&output)
                .texts
                .iter()
                .any(|t| t == "Green · ENIG · White silk")
        );
        assert!(!painted(&output).texts.iter().any(|t| t == "Soldermask"));
        assert!(click(&mut editor, &engine, &ctx, "Board Settings…")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Finish")?.is_none());
        assert_eq!(editor.subject(), Subject::Dialog);
        // Open the Soldermask dropdown, choose Blue: nothing is sent yet.
        assert!(click(&mut editor, &engine, &ctx, "Green")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Blue")?.is_none());
        let operation = click(&mut editor, &engine, &ctx, "OK")?.ok_or("OK did nothing")?;
        let expected = Fabrication {
            mask_colour: MaskColour::Blue,
            ..Fabrication::default()
        };
        let Operation::Layout(LayoutCommand::SetFabrication(issued)) = &operation else {
            return Err("the row issued another command".into());
        };
        assert_eq!(*issued, expected);
        assert_eq!(
            marked(&ctx),
            Some(Origin::Dialog(egui::Id::unique("pcb-board-setup")))
        );
        engine.apply(engine.revision(), operation)?;
        assert_eq!(engine.project().fabrication, expected);
        frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(editor.subject(), Subject::Properties);
        let model = sparksmith_solidcraft::project::build(engine.project())?;
        let blue = sparksmith_solidcraft::material::material(
            sparksmith_solidcraft::material::BodyKind::MaskTop,
            &expected,
            &sparksmith_solidcraft::stack::Stack::of(
                &engine.project().stackup,
                engine.project().fabrication.pad_finish,
            )?,
        )
        .surface()?;
        assert!(model.geometry.iter().any(|g| g.kind
            == sparksmith_solidcraft::material::BodyKind::MaskTop
            && g.surface == blue));
        // The summary follows the document, and undo restores Green.
        let (output, none) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(none.is_none());
        assert!(
            painted(&output)
                .texts
                .iter()
                .any(|t| t == "Blue · ENIG · White silk")
        );
        engine.undo()?;
        assert_eq!(engine.project().fabrication, Fabrication::default());
        Ok(())
    }

    /// Stackup… opens the docked Stackup dialog; a preset and Add layer
    /// pair edit the draft, and OK sends one `layout.edit_stackup` that the
    /// engine applies as one undo step. An odd draft cannot be sent: the
    /// core's rule says why. A removed layer that carries copper offers
    /// where its copper goes, and the edit moves it there.
    #[test]
    fn the_stackup_dialog_edits_layers_as_one_command() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(
            painted(&output)
                .texts
                .iter()
                .any(|t| t == "2 layers · 1.6 mm")
        );
        assert!(click(&mut editor, &engine, &ctx, "Board Settings…")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Copper stackup")?.is_none());
        assert_eq!(editor.subject(), Subject::Dialog);
        assert!(click(&mut editor, &engine, &ctx, "2 layers")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "6 layers")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Add pair")?.is_none());
        // One more foil makes an odd draft: OK is refused by the rule.
        assert!(click(&mut editor, &engine, &ctx, "Add core")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "OK")?.is_none());
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(
            painted(&output)
                .texts
                .iter()
                .any(|t| t.contains("even number of copper layers")),
            "the rule shows"
        );
        assert!(click(&mut editor, &engine, &ctx, "Add prepreg")?.is_none());
        let operation = click(&mut editor, &engine, &ctx, "OK")?.ok_or("OK did nothing")?;
        let Operation::Layout(LayoutCommand::EditStackup(edit)) = &operation else {
            return Err("OK issued another command".into());
        };
        assert_eq!(edit.stackup.copper.len(), 10);
        edit.stackup.check()?;
        engine.apply(engine.revision(), operation)?;
        frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(editor.subject(), Subject::Properties);
        assert_eq!(editor.stack.len(), 10);
        // Copper on Inner 7, then shrink to four layers moving it to Inner 2.
        let net = engine.project().nets[0].id;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start: [20.0, 20.0],
                    end: [30.0, 20.0],
                    width: 0.3,
                    layer: CopperLayer::Inner(7),
                },
            }),
        )?;
        assert!(click(&mut editor, &engine, &ctx, "Board Settings…")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Copper stackup")?.is_none());
        // The ten-layer build is no preset any more.
        assert!(click(&mut editor, &engine, &ctx, "Custom")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "4 layers")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Not moved")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Move to Inner 2")?.is_none());
        let operation = click(&mut editor, &engine, &ctx, "OK")?.ok_or("OK did nothing")?;
        let before = engine.project().clone();
        engine.apply(engine.revision(), operation)?;
        assert_eq!(engine.project().stackup.copper.len(), 4);
        assert_eq!(engine.project().tracks[0].layer, CopperLayer::Inner(2));
        engine.undo()?;
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// Choose… lists the fabricators' stackups for the board's two layers
    /// and nearest thickness (the demo's profile names no maker); the one
    /// taken waits in the dialog's draft, and OK sends it as one command the
    /// engine applies as one undo step.
    #[test]
    fn the_stackup_dialog_takes_a_fabricators_stackup() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let before = engine.project().clone();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        assert!(click(&mut editor, &engine, &ctx, "Board Settings…")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Copper stackup")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Choose…")?.is_none());
        // Nothing is taken by looking: OK waits.
        assert!(click(&mut editor, &engine, &ctx, "OK")?.is_none());
        assert_eq!(editor.subject(), Subject::Dialog);
        assert!(click(&mut editor, &engine, &ctx, "JLC0216A")?.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Use this stackup")?.is_none());
        let operation = click(&mut editor, &engine, &ctx, "OK")?.ok_or("OK did nothing")?;
        assert_eq!(engine.project(), &before, "it waits for OK");
        engine.apply(engine.revision(), operation)?;
        let library = sparksmith_io::fab_stackups::shipped()?;
        let taken = sparksmith_io::fab_stackups::find(&library, "jlc0216a")?;
        assert!(taken.is_build_of(&engine.project().stackup));
        let picked = engine.project().stackup.picked().ok_or("no name")?;
        assert_eq!(picked.name, taken.name);
        // The dialog shows the name of the board's stackup.
        frame(&mut editor, &engine, &ctx, vec![]);
        editor.open_stackup(engine.project());
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let shown = texts(&output);
        assert!(shown.contains(&taken.name), "{shown:?}");
        click(&mut editor, &engine, &ctx, "Cancel")?;
        frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(editor.subject(), Subject::Properties);
        engine.undo()?;
        assert_eq!(engine.project(), &before);
        Ok(())
    }

    /// The layer keys set the active layer outside a route, and a key past
    /// the stackup is unavailable with a hint.
    #[test]
    fn layer_keys_set_the_active_layer_within_the_stackup() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut engine = Engine::demo()?;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::EditStackup(
                sparksmith_core::layout::restack::StackupEdit {
                    stackup: sparksmith_core::Stackup::preset(12)?,
                    moves: Vec::new(),
                    removed: Vec::new(),
                },
            )),
        )?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        frame(&mut editor, &engine, &ctx, vec![]);
        editor.select_layer(9);
        assert_eq!(editor.layer, CopperLayer::Inner(9));
        assert!(editor.pending_via.is_none(), "no route: no via");
        assert_eq!(editor.layer_key_id(), Some("pcb.layer-10"));
        assert_eq!(editor.layer_label(&ctx), "Inner 9 (0)");
        editor.select_layer(11);
        assert_eq!(editor.layer, CopperLayer::Bottom);
        assert_eq!(editor.layer_key_id(), None);
        assert!(editor.layer_at(12).is_err());
        editor.select_layer(12);
        assert_eq!(
            editor.layer,
            CopperLayer::Bottom,
            "past the stackup: nothing"
        );
        Ok(())
    }
    #[test]
    fn sync_preview_cancels_cleanly_and_requires_recompute_after_document_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let first = engine.project().instances[0].clone();
        engine.apply(
            engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R3".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, 0.0])),
                    physical: first.physical,
                },
            )),
        )?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.update.begin(&engine, Change::SyncPcb {});
        let before = engine.project().clone();
        let revision = engine.revision();
        assert!(click(&mut editor, &engine, &ctx, "Cancel")?.is_none());
        assert!(!editor.update.is_open());
        assert_eq!(engine.project(), &before);
        assert_eq!(engine.revision(), revision);

        editor.update.begin(&engine, Change::SyncPcb {});
        engine.apply(
            engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::SetDesignator {
                instance: first.id,
                designator: "R9".into(),
            }),
        )?;
        assert!(click(&mut editor, &engine, &ctx, "Apply update")?.is_none());
        assert!(editor.update.is_open());
        assert!(click(&mut editor, &engine, &ctx, "Recompute")?.is_none());
        let operation =
            click(&mut editor, &engine, &ctx, "Apply update")?.ok_or("missing reviewed update")?;
        let Operation::Update(request) = &operation else {
            return Err("sync bypassed the review command".into());
        };
        assert_eq!(request.expected_revision, engine.revision());
        engine.apply(engine.revision(), operation)?;
        assert!(layout::sync_preview(engine.project()).is_empty());
        assert_eq!(engine.project().placements.len(), 3);
        Ok(())
    }

    /// The demo plus R3, placed on the schematic but not yet on the board.
    fn with_unplaced() -> Result<(Engine, Id), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let first = engine.project().instances[0].clone();
        engine.apply(
            engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R3".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, 0.0])),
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

    /// B-a: an unplaced instance gets its own header and body, which agree,
    /// and the body's one action opens the Update PCB review.
    #[test]
    fn an_unplaced_instance_reads_not_placed_and_offers_update_pcb()
    -> Result<(), Box<dyn std::error::Error>> {
        let (engine, r3) = with_unplaced()?;
        assert!(!engine.project().placements.iter().any(|p| p.instance == r3));
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(Some(r3), None, None);
        let header = editor.header(&engine);
        // Designator · shown value · package, as the schematic header reads.
        assert_eq!(
            (header.title.as_str(), header.kind),
            ("R3 · Resistor package", "Not placed")
        );
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let has = |label: &str| {
            output
                .shapes
                .iter()
                .any(|s| text_position(&s.shape, label).is_some())
        };
        assert!(has("Not on the board yet"));
        // Not the Board body under a placement header.
        assert!(!has("Finish"));
        assert!(click(&mut editor, &engine, &ctx, "Update PCB…")?.is_none());
        assert!(editor.update.is_open());
        assert_eq!(editor.header(&engine).title, "Update PCB");
        // A placed instance still reads as a placement.
        let (r1, _) = ids(&engine);
        let mut placed = PcbEditor::default();
        placed.set_selection(Some(r1), None, None);
        assert_eq!(placed.header(&engine).kind, "Placement");
        Ok(())
    }

    #[test]
    fn finding_rows_locate_pads_tracks_and_nets() {
        use sparksmith_core::diagnostics::ObjectRef;
        let pad = ObjectRef::Pad {
            instance: 7,
            pad: sparksmith_core::PadId(1),
        };
        assert_eq!(
            locate(&[ObjectRef::Net { id: 3 }, pad]),
            Some((Some(7), None, None))
        );
        assert_eq!(
            locate(&[ObjectRef::Net { id: 3 }, ObjectRef::Track { id: 5 }]),
            Some((None, Some(5), Some(3)))
        );
        assert_eq!(
            locate(&[ObjectRef::Net { id: 3 }]),
            Some((None, None, Some(3)))
        );
        assert_eq!(locate(&[]), None);
    }

    /// B-c: unapplied Position, Rotation and Side edits are dropped when the
    /// tool or the selected subject changes; the form shows the document.
    #[test]
    fn staged_placement_edits_are_discarded_on_tool_or_subject_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let (r1, r2) = ids(&engine);
        let placement = |id| {
            engine
                .project()
                .placements
                .iter()
                .find(|p| p.instance == id)
                .cloned()
                .ok_or("fixture placement missing")
        };
        let before = placement(r1)?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let stage = |editor: &mut PcbEditor| {
            editor.position = [12.0, 9.5];
            editor.rotation = 90.0;
            editor.placement_layer = Layer::Bottom;
        };
        let shown = |editor: &PcbEditor| (editor.position, editor.rotation, editor.placement_layer);
        let document = (before.position_mm(), before.rotation_deg(), before.layer);
        editor.set_selection(Some(r1), None, None);
        frame(&mut editor, &engine, &ctx, vec![]);
        for tool in ["route", "select"] {
            stage(&mut editor);
            editor.on_tool(tool, &engine);
            frame(&mut editor, &engine, &ctx, vec![]);
            assert_eq!(shown(&editor), document, "after the {tool} tool");
        }
        // Another part and back, and a re-selection of the same part.
        stage(&mut editor);
        editor.set_selection(Some(r2), None, None);
        frame(&mut editor, &engine, &ctx, vec![]);
        let other = placement(r2)?;
        assert_eq!(
            shown(&editor),
            (other.position_mm(), other.rotation_deg(), other.layer)
        );
        editor.set_selection(Some(r1), None, None);
        frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(shown(&editor), document);
        stage(&mut editor);
        editor.set_selection(Some(r1), None, None);
        frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(shown(&editor), document);
        Ok(())
    }

    /// The demo with every footprint replaced by a plated through-hole
    /// oblong (slot and via) and a turned custom SMD land, plus silkscreen,
    /// courtyard, assembly and designator graphics; R1 at (20, 20) on the
    /// top and R2 far away at (45, 20) on the bottom.
    fn shaped_board() -> Result<Engine, Box<dyn std::error::Error>> {
        use sparksmith_core::library::{
            DrawingLayer, Fill, FootprintGraphic, Hole, HoleShape, Item, Outline, PadShape, PadVia,
            Segment, Side, designator_placeholder,
        };
        let engine = Engine::demo()?;
        let mut file = engine.to_file();
        for footprint in &mut file.project.library.footprints {
            let f = &mut footprint.definition;
            if f.pads.len() != 2 {
                continue;
            }
            let pth = &mut f.pads[0];
            pth.kind = PadKind::PlatedThrough;
            pth.position = pt([-1.5, 0.0]);
            pth.shape = PadShape::Oblong {
                size: pt([1.6, 2.4]),
            };
            pth.hole = Some(Hole {
                shape: HoleShape::Slot {
                    width_nm: nm(0.6),
                    length_nm: nm(1.2),
                    angle_mdeg: mdeg(90.0),
                },
                plated: true,
                offset: pt([0.0, 0.0]),
            });
            pth.vias = vec![PadVia {
                id: sparksmith_core::library::ApertureId(1),
                at: pt([0.0, 0.9]),
                drill_nm: nm(0.2),
            }];
            let smd = &mut f.pads[1];
            smd.position = pt([1.5, 0.0]);
            smd.rotation_mdeg = mdeg(30.0);
            smd.shape = PadShape::Custom {
                outline: Outline {
                    start: pt([-0.6, -0.6]),
                    segments: vec![
                        Segment::Line {
                            to: pt([0.6, -0.6]),
                        },
                        Segment::Arc(sparksmith_core::units::ArcNm::from_bulge_mm(
                            [0.6, -0.6],
                            [0.6, 0.6],
                            0.6,
                        )?),
                        Segment::Line {
                            to: pt([-0.6, 0.6]),
                        },
                        Segment::Line {
                            to: pt([-0.6, -0.6]),
                        },
                    ],
                },
            };
            let shape = |id, layer, shape| FootprintGraphic {
                id: sparksmith_core::GraphicId(id),
                layer,
                side: Side::Component,
                item: Item::Shape {
                    shape: crate::schematic_editor::shape_nm(shape),
                    width_nm: crate::schematic_editor::nm(0.15),
                    fill: Fill::None,
                },
            };
            f.graphics = vec![
                shape(
                    10,
                    DrawingLayer::Silkscreen,
                    CoreShape::Line {
                        a: [-2.0, 2.0],
                        b: [2.0, 2.0],
                    },
                ),
                shape(
                    11,
                    DrawingLayer::Courtyard,
                    CoreShape::rect([-3.0, -2.5], [3.0, 2.5]),
                ),
                shape(
                    12,
                    DrawingLayer::Assembly,
                    CoreShape::rect([-2.5, -1.5], [2.5, 1.5]),
                ),
                designator_placeholder(
                    sparksmith_core::GraphicId(13),
                    crate::schematic_editor::pt([0.0, 3.2]),
                    DrawingLayer::Silkscreen,
                ),
            ];
            f.next_local = f.next_local.max(14);
        }
        let mut engine = Engine::from_file(file)?;
        let (r1, r2) = ids(&engine);
        for (instance, position, layer) in [
            (r1, [20.0, 20.0], Layer::Top),
            (r2, [45.0, 20.0], Layer::Bottom),
        ] {
            engine.apply(
                engine.revision(),
                Operation::Layout(LayoutCommand::MoveParts {
                    moves: vec![sparksmith_core::layout::arrange::PartMove {
                        instance,
                        position,
                        rotation_deg: 0.0,
                        layer,
                    }],
                    copper: None,
                }),
            )?;
        }
        Ok(engine)
    }

    /// One Layout frame of the canvas at 900 × 700 pixels.
    fn canvas_frame(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<Operation>) {
        let mut command = None;
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                command = editor.canvas(ui, engine);
            },
        );
        (output, command)
    }

    /// Fill and stroke colours and text painted in one frame.
    #[derive(Default)]
    struct Painted {
        colors: Vec<Color32>,
        texts: Vec<String>,
    }

    fn collect(shape: &Shape, out: &mut Painted) {
        let stroke_color = |c: &egui::epaint::ColorMode| match c {
            egui::epaint::ColorMode::Solid(c) => Some(*c),
            _ => None,
        };
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            Shape::Path(path) => {
                out.colors.push(path.fill);
                out.colors.extend(stroke_color(&path.stroke.color));
            }
            Shape::Mesh(mesh) => out.colors.extend(mesh.vertices.iter().map(|v| v.color)),
            Shape::Circle(circle) => out.colors.push(circle.fill),
            Shape::LineSegment { stroke, .. } => out.colors.push(stroke.color),
            Shape::Text(text) => out.texts.push(text.galley.job.text.clone()),
            _ => {}
        }
    }

    fn painted(output: &egui::FullOutput) -> Painted {
        let mut out = Painted::default();
        for shape in &output.shapes {
            collect(&shape.shape, &mut out);
        }
        out
    }

    /// Layout draws each pad shape, its holes and every graphic layer from
    /// the core placement queries, and the layer toggles hide them without
    /// rebuilding the cached board.
    #[test]
    fn layout_draws_pad_shapes_holes_and_graphic_layers_with_toggles()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = shaped_board()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let ink = BoardInk::get();
        let board = crate::palette::board();
        let all = painted(&output);
        for (what, color) in [
            ("top copper", ink.on_board(board.copper_top, 1.0)),
            // Seen from the top, bottom copper is the dimmed far side.
            (
                "bottom copper",
                ink.on_board(board.copper_bottom, FAR_SHADE),
            ),
            ("drill", ink.drill),
            ("silkscreen", ink.silkscreen),
            ("courtyard", ink.courtyard),
        ] {
            assert!(all.colors.contains(&color), "{what} not painted");
        }
        // Courtyard and silkscreen are drawn above the copper (spec order).
        let last = |c: Color32| all.colors.iter().rposition(|x| *x == c);
        let first = |c: Color32| all.colors.iter().position(|x| *x == c);
        assert!(first(ink.courtyard) > last(ink.on_board(board.copper_top, 1.0)));
        assert!(first(ink.silkscreen) > last(ink.on_board(board.copper_top, 1.0)));
        // R2 is on the bottom: its silkscreen is the dimmed far side.
        assert!(
            all.colors
                .contains(&ink.on_board(ink.silkscreen, FAR_SHADE))
        );
        // The designator graphics label the parts; no extra label is drawn.
        assert_eq!(all.texts.iter().filter(|t| *t == "R1").count(), 1);
        assert_eq!(all.texts.iter().filter(|t| *t == "R2").count(), 1);
        // Every pad, both placements: two holes and a via each for the
        // through-hole pad, the custom land flattened with its arc.
        assert_eq!(editor.board_pads.len(), 4);
        assert!(
            editor
                .board_pads
                .iter()
                .all(|p| { p.placed.pad.kind != PadKind::PlatedThrough || p.holes.len() == 2 })
        );
        let custom = editor
            .board_pads
            .iter()
            .find(|p| p.placed.pad.kind == PadKind::Smd)
            .ok_or("custom pad missing")?;
        assert!(custom.outline.flatten(0.01).len() > 5);

        let cached = editor.board_pads.as_ptr();
        editor.layers.silk_top = false;
        editor.layers.silk_bottom = false;
        editor.layers.courtyard = false;
        editor.layers.holes = false;
        editor.layers.copper_bottom = false;
        editor.set_selection(Some(ids(&engine).0), None, None);
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let hidden = painted(&output);
        for (what, color) in [
            ("bottom copper", ink.on_board(board.copper_bottom, 1.0)),
            (
                "dimmed bottom copper",
                ink.on_board(board.copper_bottom, FAR_SHADE),
            ),
            ("drill", ink.drill),
            ("silkscreen", ink.silkscreen),
            ("courtyard", ink.courtyard),
        ] {
            assert!(!hidden.colors.contains(&color), "hidden {what} painted");
        }
        // Hidden silkscreen hides the designator; no fallback label
        // replaces it.
        assert_eq!(hidden.texts.iter().filter(|t| *t == "R1").count(), 0);
        // Layers and selection are display state: the board is not rebuilt.
        assert_eq!(editor.board_pads.as_ptr(), cached);
        Ok(())
    }

    /// VM check #7: a 3D pick selects as a Layout click on the same object.
    /// A pad picks its part and lights the pad's net in both views (pads
    /// are not selected on their own); a part's body picks the part.
    #[test]
    fn a_3d_pick_selects_as_a_layout_click() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let engine = Engine::demo()?;
        let model = sparksmith_solidcraft::project::build(engine.project())?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut layout = PcbEditor::default();
        canvas_frame(&mut layout, &engine, &ctx, vec![]);
        let state = |e: &PcbEditor| {
            (
                e.selected_instance(),
                e.selected_track(),
                e.via,
                e.net,
                e.highlighted_net(),
            )
        };
        let mut picked = PcbEditor::default();
        let mut pads = 0;
        for source in model.sources.iter().filter(|s| s.pad.is_some()) {
            let pad = layout
                .board_pads
                .iter()
                .map(|b| &b.placed)
                .find(|p| Some(p.instance) == source.instance && Some(p.pad.id) == source.pad)
                .ok_or("the pad in Layout")?;
            layout.select_at(engine.project(), pad.center(), 0.0, TextMetric::default());
            picked.select_picked(&[source]);
            assert_eq!(state(&picked), state(&layout), "{}", source.label);
            assert_eq!(
                picked.selected_instance(),
                source.instance,
                "{}",
                source.label
            );
            pads += 1;
        }
        assert!(pads > 0);
        assert!(
            model
                .sources
                .iter()
                .any(|s| s.pad.is_some() && s.net.is_some()),
            "a pad with a net was checked"
        );
        let body = model
            .sources
            .iter()
            .find(|s| s.pad.is_none() && s.instance.is_some())
            .ok_or("a part body")?;
        picked.select_picked(&[body]);
        assert_eq!(
            state(&picked),
            (body.instance, None, None, None, None),
            "{}",
            body.label
        );
        picked.select_picked(&[]);
        assert_eq!(state(&picked), (None, None, None, None, None));
        Ok(())
    }

    /// Clicks pick through the core queries, respect hidden layers and land
    /// on the same board point when the view is seen from the bottom.
    #[test]
    fn clicks_pick_pads_and_graphics_on_visible_layers_from_either_side()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = shaped_board()?;
        let (r1, r2) = ids(&engine);
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let metric = TextMetric::default();
        let project = engine.project();
        // The silkscreen line of R1 sits outside its pads and envelope.
        editor.select_at(project, [20.5, 22.0], 0.05, metric);
        assert_eq!(editor.selected_instance(), Some(r1));
        editor.set_selection(None, None, None);
        editor.layers.silk_top = false;
        editor.layers.courtyard = false;
        editor.layers.assembly = false;
        editor.select_at(project, [20.5, 22.0], 0.05, metric);
        assert_eq!(editor.selected_instance(), None);
        // The bottom part's surface land is on hidden bottom copper.
        editor.layers.copper_bottom = false;
        let r2_smd = editor
            .board_pads
            .iter()
            .map(|b| &b.placed)
            .find(|p| p.instance == r2 && p.pad.kind == PadKind::Smd)
            .map(PlacedPad::center)
            .ok_or("R2 land")?;
        editor.select_at(project, r2_smd, 0.0, metric);
        assert_ne!(editor.selected_instance(), Some(r2));
        editor.layers = Layers::default();
        editor.select_at(project, r2_smd, 0.0, metric);
        assert_eq!(editor.selected_instance(), Some(r2));
        assert_eq!(
            editor.net,
            editor
                .board_pads
                .iter()
                .map(|b| &b.placed)
                .find(|p| p.instance == r2 && p.pad.kind == PadKind::Smd)
                .and_then(|p| p.net)
        );

        // Seen from the bottom, a click on the screen point of R1's
        // through-hole pad still selects R1.
        editor.set_selection(None, None, None);
        editor.from_bottom = true;
        let pth = editor
            .board_pads
            .iter()
            .map(|b| &b.placed)
            .find(|p| p.instance == r1 && p.pad.kind == PadKind::PlatedThrough)
            .map(PlacedPad::center)
            .ok_or("R1 through-hole pad")?;
        let view = BoardView::new(
            View {
                origin: Pos2::new(100.0, 600.0),
                scale: 10.0,
            },
            project.board_size.to_mm_f64()[0],
            true,
        );
        let at = view.screen(pth);
        // Mirrored in x about the board centre, y unchanged.
        assert!((at.x - (100.0 + (60.0 - pth[0]) as f32 * 10.0)).abs() < 1e-3);
        let back = view.world(at);
        assert!((back[0] - pth[0]).abs() < 1e-4 && (back[1] - pth[1]).abs() < 1e-4);
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let screen_pad = output
            .shapes
            .iter()
            .find_map(|s| text_position(&s.shape, "1"))
            .ok_or("pad number 1 not drawn")?;
        let click = vec![
            egui::Event::PointerMoved(screen_pad),
            egui::Event::PointerButton {
                pos: screen_pad,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: screen_pad,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, none) = canvas_frame(&mut editor, &engine, &ctx, click);
        assert!(none.is_none());
        // R1's pads are drawn (and so numbered) first.
        assert_eq!(editor.selected_instance(), Some(r1));
        assert!((editor.board_pads[0].placed.center()[0] - pth[0]).abs() < 1e-9);
        Ok(())
    }

    /// Run 3, finding 11: a pad number shows only where it fits inside its
    /// pad, so fine-pitch numbers ("A1B12" on a USB-C receptacle) don't
    /// stack over each other and the designator at fit zoom.
    #[test]
    fn a_pad_number_shows_only_inside_its_pad() -> Result<(), Box<dyn std::error::Error>> {
        let mut file = shaped_board()?.to_file();
        for footprint in &mut file.project.library.footprints {
            if let Some(pad) = footprint
                .definition
                .pads
                .iter_mut()
                .find(|p| p.kind == PadKind::PlatedThrough)
            {
                pad.number = "A1B12".into();
            }
        }
        let engine = Engine::from_file(file)?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let texts = painted(&output).texts;
        // The 1.6 mm pad is too narrow for five characters at fit zoom;
        // the custom pad's "2" fits.
        assert!(!texts.iter().any(|t| t == "A1B12"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "2"), "{texts:?}");
        Ok(())
    }

    /// Routing snaps to a pad's exact outline: just outside the rounded end
    /// of R1's oblong through-hole pad, far from its centre, snaps; inside
    /// its extent's corner but clear of the rounded end, it does not.
    #[test]
    fn route_snap_reaches_the_exact_pad_outline() -> Result<(), Box<dyn std::error::Error>> {
        let engine = shaped_board()?;
        let (r1, _) = ids(&engine);
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        let pth = editor
            .board_pads
            .iter()
            .map(|b| &b.placed)
            .find(|p| p.instance == r1 && p.pad.kind == PadKind::PlatedThrough)
            .ok_or("R1 through-hole pad")?;
        let (c, id) = (pth.center(), pth.pad.id);
        // The oblong is 1.6 × 2.4 mm: its top is 1.2 mm above the centre.
        // At 10 px/mm the 8 px reach is 0.8 mm.
        let snapped = |at: Point, scale: f32| editor.route_snap(at, scale).map(|p| p.pad.id);
        assert_eq!(snapped([c[0], c[1] + 1.25], 10.0), Some(id));
        assert_eq!(snapped([c[0], c[1] + 2.2], 10.0), None);
        // The extent's corner (0.75, 1.15) is 0.26 mm from the rounded end:
        // outside the 0.2 mm reach at 40 px/mm.
        assert_eq!(snapped([c[0] + 0.75, c[1] + 1.15], 40.0), None);
        assert_eq!(snapped([c[0] + 0.75, c[1] + 1.15], 10.0), Some(id));
        assert_eq!(snapped(c, 40.0), Some(id));
        Ok(())
    }

    /// The airwires the editor caches per revision are the core's, and
    /// its courtyard markers are the courtyard overlaps of the one report
    /// of every issue, which it projects rather than checking again.
    #[test]
    fn cached_airwires_and_markers_match_the_core() -> Result<(), Box<dyn std::error::Error>> {
        let engine = shaped_board()?;
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        assert_eq!(editor.airwires, layout::airwires(engine.project()));
        let expected: Vec<(Id, Id)> = layout::checks(engine.project(), engine.check_settings())
            .iter()
            .filter(|f| f.code == layout::courtyard::COURTYARD_OVERLAP)
            .filter_map(|f| {
                let mut parts = f.objects.iter().filter_map(|o| match o {
                    sparksmith_core::diagnostics::ObjectRef::Instance { id } => Some(*id),
                    _ => None,
                });
                Some((parts.next()?, parts.next()?))
            })
            .collect();
        assert_eq!(editor.courtyard_overlaps(), expected.as_slice());
        Ok(())
    }

    /// Zooming keeps the board point under the cursor fixed, from either
    /// side and at any pan.
    #[test]
    fn zoom_pan_keeps_the_board_point_under_the_cursor() {
        let rect = Rect::from_min_size(Pos2::new(40.0, 30.0), egui::vec2(900.0, 700.0));
        let board = [60.0, 40.0];
        for from_bottom in [false, true] {
            for (pan, pointer) in [
                (Vec2::ZERO, Pos2::new(200.0, 500.0)),
                (egui::vec2(-80.0, 35.0), Pos2::new(700.0, 120.0)),
            ] {
                for (before, after) in [(1.0, 1.7), (3.0, 0.4)] {
                    let fixed = board_view(rect, board, before, pan, from_bottom).world(pointer);
                    let pan = zoom_pan(rect, board, before, after, pan, pointer);
                    let view = board_view(rect, board, after, pan, from_bottom);
                    let at = view.world(pointer);
                    assert!(
                        (at[0] - fixed[0]).abs() < 1e-3 && (at[1] - fixed[1]).abs() < 1e-3,
                        "{from_bottom} {before}→{after}: {at:?} vs {fixed:?}"
                    );
                    assert!((view.view.scale / fit_scale(rect, board) - after).abs() < 1e-5);
                }
            }
        }
    }

    /// The fitted board keeps its margin clear of the navigation bar at
    /// the canvas's bottom (the fit and layers buttons and the gap under
    /// them), so a label under the board's bottom edge is not drawn under
    /// the buttons.
    #[test]
    fn the_fitted_board_leaves_room_for_the_navigation_bar() {
        let t = Tokens::get();
        let rect = Rect::from_min_size(Pos2::new(40.0, 30.0), egui::vec2(900.0, 500.0));
        let bar_top = rect.bottom() - (t.control_height + 2.0 * t.space_4 + t.space_16);
        let board = [40.0, 30.0];
        for from_bottom in [false, true] {
            let view = board_view(rect, board, 1.0, Vec2::ZERO, from_bottom);
            let low = [[0.0, 0.0], [board[0], 0.0], [0.0, board[1]], board]
                .into_iter()
                .map(|p| view.screen(p).y)
                .fold(f32::MIN, f32::max);
            let high = [[0.0, 0.0], [board[0], 0.0], [0.0, board[1]], board]
                .into_iter()
                .map(|p| view.screen(p).y)
                .fold(f32::MAX, f32::min);
            assert!(
                bar_top - low >= high - rect.top() - 1e-3,
                "{from_bottom}: board {high}..{low}, bar at {bar_top}"
            );
        }
    }

    /// A pinch over the canvas zooms about the pointer: the pad the
    /// pointer rests on stays under it.
    #[test]
    fn pinch_zooms_the_canvas_about_the_pointer() -> Result<(), Box<dyn std::error::Error>> {
        let engine = shaped_board()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let pad_label = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .find_map(|s| text_position(&s.shape, "1"))
        };
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let before = pad_label(&output).ok_or("pad number 1 not drawn")?;
        canvas_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![egui::Event::PointerMoved(before), egui::Event::Zoom(1.5)],
        );
        assert!((editor.zoom - 1.5).abs() < 1e-5, "{}", editor.zoom);
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let after = pad_label(&output).ok_or("pad number 1 not drawn after zoom")?;
        assert!((after - before).length() < 0.5, "{before:?} → {after:?}");
        Ok(())
    }

    /// Two fingers pan the board with the fingers and never zoom; a mouse
    /// wheel notch zooms.
    #[test]
    fn two_fingers_pan_the_canvas_and_the_wheel_zooms() -> Result<(), Box<dyn std::error::Error>> {
        use crate::navigation::tests::{notch, swipe};
        let engine = shaped_board()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let (zoom, pan) = (editor.zoom, editor.pan);
        let mut events = vec![egui::Event::PointerMoved(Pos2::new(300.0, 300.0))];
        events.extend(swipe(egui::vec2(4.0, -6.0), egui::Modifiers::NONE, 3));
        canvas_frame(&mut editor, &engine, &ctx, events);
        assert_eq!(editor.zoom, zoom, "two fingers must not zoom");
        assert_eq!(editor.pan - pan, egui::vec2(12.0, -18.0));
        for _ in 0..20 {
            canvas_frame(&mut editor, &engine, &ctx, vec![]);
        }
        assert_eq!(editor.zoom, zoom, "nor their smoothing tail");
        canvas_frame(&mut editor, &engine, &ctx, vec![notch(1.0)]);
        for _ in 0..20 {
            canvas_frame(&mut editor, &engine, &ctx, vec![]);
        }
        assert!(editor.zoom > zoom, "{zoom} → {}", editor.zoom);
        Ok(())
    }

    /// The refusal origin the last `frame` marked for its operation.
    fn marked(ctx: &egui::Context) -> Option<Origin> {
        ctx.data(|d| d.get_temp::<Option<Origin>>(egui::Id::unique("test-mark")))
            .flatten()
    }

    fn texts(output: &egui::FullOutput) -> Vec<String> {
        painted(output).texts
    }

    fn placement_of(engine: &Engine, id: Id) -> Result<Placement, Box<dyn std::error::Error>> {
        Ok(engine
            .project()
            .placements
            .iter()
            .find(|p| p.instance == id)
            .cloned()
            .ok_or("fixture placement missing")?)
    }

    /// A Position edit commits live once the field is left: one Move with
    /// both coordinates, sent once, marked as the Position field's. A
    /// locked placement commits nothing.
    #[test]
    fn a_left_position_field_commits_one_move_and_lock_stops_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let before = placement_of(&engine, r1)?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(Some(r1), None, None);
        let (_, none) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(none.is_none(), "an unedited card sends nothing");
        assert_eq!(editor.position, before.position_mm());
        // What typing 12 and 9.5 into Position leaves once focus moves on.
        editor.position = [12.0, 9.5];
        let (_, operation) = frame(&mut editor, &engine, &ctx, vec![]);
        let operation = operation.ok_or("the left field did not commit")?;
        let Operation::Layout(LayoutCommand::MoveParts { moves, .. }) = &operation else {
            return Err("Position issued another command".into());
        };
        let [moved] = moves.as_slice() else {
            return Err("Position issued multiple moves".into());
        };
        assert_eq!(
            (
                moved.instance,
                moved.position,
                moved.rotation_deg,
                moved.layer
            ),
            (r1, [12.0, 9.5], before.rotation_deg(), before.layer)
        );
        assert_eq!(marked(&ctx), Some(Origin::Field(Field::Position.id())));
        // Not resent while the document has not caught up.
        assert!(frame(&mut editor, &engine, &ctx, vec![]).1.is_none());
        engine.apply(engine.revision(), operation)?;
        assert_eq!(placement_of(&engine, r1)?.position_mm(), [12.0, 9.5]);
        assert!(frame(&mut editor, &engine, &ctx, vec![]).1.is_none());
        // A rotation edit is its own step, keeping the position.
        editor.rotation = 90.0;
        let Some(Operation::Layout(LayoutCommand::MoveParts { moves, .. })) =
            frame(&mut editor, &engine, &ctx, vec![]).1
        else {
            return Err("Rotation did not commit a move".into());
        };
        let [moved] = moves.as_slice() else {
            return Err("Rotation issued multiple moves".into());
        };
        assert_eq!((moved.position, moved.rotation_deg), ([12.0, 9.5], 90.0));
        // Locked: the fields are disabled and nothing commits.
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::LockObjects {
                objects: sparksmith_core::layout::several::Objects {
                    parts: vec![r1],
                    ..Default::default()
                },
                locked: true,
            }),
        )?;
        frame(&mut editor, &engine, &ctx, vec![]);
        editor.position = [1.0, 1.0];
        assert!(frame(&mut editor, &engine, &ctx, vec![]).1.is_none());
        assert!(click(&mut editor, &engine, &ctx, "Rotate 90°")?.is_none());
        Ok(())
    }

    /// A Position outside the working area is refused by the engine; the
    /// refusal comes back to the field, which keeps the typed value marked
    /// with the engine's bounds under it, and the document is unchanged.
    #[test]
    fn a_refused_position_shows_under_the_field_and_is_not_resent()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let before = engine.project().clone();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(Some(r1), None, None);
        frame(&mut editor, &engine, &ctx, vec![]);
        editor.position = [-1500.0, 9.0];
        let operation = frame(&mut editor, &engine, &ctx, vec![])
            .1
            .ok_or("the field did not commit")?;
        let origin = marked(&ctx).ok_or("no origin marked")?;
        let error = engine
            .apply(engine.revision(), operation)
            .err()
            .ok_or("the engine took a part outside the working area")?;
        assert_eq!(engine.project(), &before);
        // The app hands it back during the frame that applied it.
        let mut refused = Some(refusal::Refused { origin, error });
        crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            if let Some(refused) = refused.take() {
                refusal::hand_back(ui.ctx(), refused, false);
            }
        });
        let (output, again) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(again.is_none(), "a refused value is not resent");
        let shown = texts(&output);
        assert!(
            shown
                .iter()
                .any(|t| t == "R1 must stay within -1000 to 2000 mm on each axis"),
            "{shown:?}"
        );
        assert_eq!(editor.position, [-1500.0, 9.0], "the typed value stays");
        assert!(refusal::unclaimed(&ctx).is_empty(), "the field claimed it");
        // Another subject drops the edit and its refusal.
        editor.set_selection(None, None, None);
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(
            !texts(&output)
                .iter()
                .any(|t| t.contains("must stay within"))
        );
        Ok(())
    }

    /// The placement footer: Rotate 90° and Flip issue one Move each, and
    /// Schematic › asks the app to show the symbol.
    #[test]
    fn the_placement_footer_rotates_flips_and_opens_the_schematic()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let before = placement_of(&engine, r1)?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(Some(r1), None, None);
        assert!(editor.card(&engine).footer);
        let Some(Operation::Layout(LayoutCommand::MoveParts { moves, .. })) =
            click(&mut editor, &engine, &ctx, "Rotate 90°")?
        else {
            return Err("Rotate 90° issued no move".into());
        };
        let [moved] = moves.as_slice() else {
            return Err("Rotate 90° issued multiple moves".into());
        };
        assert_eq!(
            moved.rotation_deg,
            (before.rotation_deg() + 90.0).rem_euclid(360.0)
        );
        // A refusal toast names the action and the part (round 4 Q2).
        let action = || {
            ctx.data(|d| d.get_temp::<Option<String>>(egui::Id::unique("test-action")))
                .flatten()
        };
        assert_eq!(action().as_deref(), Some("rotate R1"));
        let Some(Operation::Layout(LayoutCommand::MoveParts { moves, .. })) =
            click(&mut editor, &engine, &ctx, "Flip")?
        else {
            return Err("Flip issued no move".into());
        };
        let [moved] = moves.as_slice() else {
            return Err("Flip issued multiple moves".into());
        };
        assert_eq!(moved.layer, opposite(before.layer));
        assert_eq!(action().as_deref(), Some("flip R1"));
        assert!(click(&mut editor, &engine, &ctx, "Schematic ›")?.is_none());
        assert_eq!(editor.take_show_in_schematic(), Some(r1));
        assert_eq!(editor.take_show_in_schematic(), None);
        Ok(())
    }

    /// Connections lists every pad with its net and routing state from the
    /// core's unrouted findings; routing the net makes both pads routed.
    #[test]
    fn connections_follow_the_core_unrouted_findings() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        let rows = editor.connections(r1);
        assert_eq!(rows.len(), 2);
        let pad2 = rows
            .iter()
            .find(|r| r.pad == "Pad 2")
            .ok_or("R1 pad 2 missing")?;
        assert!(pad2.net.is_some());
        assert!(pad2.unrouted);
        assert_eq!(pad2.state, "unrouted");
        let routed = routed_board()?;
        let mut editor = PcbEditor::default();
        editor.sync(&routed);
        let pad2 = editor
            .connections(r1)
            .into_iter()
            .find(|r| r.pad == "Pad 2")
            .ok_or("R1 pad 2 missing")?;
        assert_eq!((pad2.state, pad2.unrouted), ("routed", false));
        Ok(())
    }

    /// The Track card: header "Track · net", the ends it meets, and live
    /// Width and Layer edits through `layout.track_set`; Delete track sits
    /// in the footer.
    #[test]
    fn the_track_card_edits_width_and_layer_live() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = routed_board()?;
        let track = engine.project().tracks[0].clone();
        let net = engine.project().net_name(track.net).to_owned();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(None, Some(track.id), Some(track.net));
        let header = editor.header(&engine);
        assert_eq!(
            (header.title.as_str(), header.kind),
            (format!("Track · {net}").as_str(), "Track")
        );
        let (output, none) = frame(&mut editor, &engine, &ctx, vec![]);
        assert!(none.is_none());
        let shown = texts(&output);
        assert!(
            shown.iter().any(|t| t == "R1 pad 2 → R2 pad 1"),
            "{shown:?}"
        );
        assert!(shown.iter().any(|t| t == "5.6 mm"), "{shown:?}");
        editor.track_width = 0.5;
        let operation = frame(&mut editor, &engine, &ctx, vec![])
            .1
            .ok_or("Width did not commit")?;
        let Operation::Layout(LayoutCommand::SetTrack {
            id,
            width,
            layer,
            teardrop,
        }) = &operation
        else {
            return Err("Width issued another command".into());
        };
        assert_eq!(
            (*id, *width, *layer, *teardrop),
            (track.id, Some(0.5), None, None)
        );
        assert_eq!(marked(&ctx), Some(Origin::Field(Field::TrackWidth.id())));
        engine.apply(engine.revision(), operation)?;
        assert_eq!(engine.project().tracks[0].width_mm(), 0.5);
        assert_eq!(engine.project().tracks[0].id, track.id);
        // Layer: open the dropdown, choose Bottom.
        assert!(click(&mut editor, &engine, &ctx, "Top")?.is_none());
        let Some(Operation::Layout(LayoutCommand::SetTrack { layer, width, .. })) =
            click(&mut editor, &engine, &ctx, "Bottom")?
        else {
            return Err("Layer issued no track edit".into());
        };
        assert_eq!((layer, width), (Some(Layer::Bottom.into()), None));
        let Some(Operation::Layout(LayoutCommand::DeleteObjects { objects })) =
            click(&mut editor, &engine, &ctx, "Delete track")?
        else {
            return Err("Delete track did nothing".into());
        };
        assert_eq!(objects.tracks, [track.id]);
        Ok(())
    }

    /// Precision run finding 2: Delete and Backspace delete the selected
    /// track with the Delete track button's command, as one undo step;
    /// with Route armed, Backspace is Route's own key.
    #[test]
    fn delete_and_backspace_delete_the_selected_track() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = routed_board()?;
        let track = engine.project().tracks[0].clone();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for key in [egui::Key::Delete, egui::Key::Backspace] {
            let mut editor = PcbEditor::default();
            editor.set_selection(None, Some(track.id), Some(track.net));
            canvas_frame(&mut editor, &engine, &ctx, vec![]);
            let (_, operation) = canvas_frame(&mut editor, &engine, &ctx, vec![press(key)]);
            assert!(
                matches!(
                    &operation,
                    Some(Operation::Layout(LayoutCommand::DeleteObjects { objects }))
                        if objects.tracks == [track.id]
                ),
                "{key:?}"
            );
            // Nothing selected: the key does nothing.
            editor.set_selection(None, None, None);
            assert!(
                canvas_frame(&mut editor, &engine, &ctx, vec![press(key)])
                    .1
                    .is_none()
            );
        }
        let mut editor = PcbEditor::default();
        editor.set_selection(None, Some(track.id), Some(track.net));
        editor.tool = Tool::Route;
        let (_, operation) = canvas_frame(
            &mut editor,
            &engine,
            &ctx,
            vec![press(egui::Key::Backspace)],
        );
        assert!(
            !matches!(
                operation,
                Some(Operation::Layout(LayoutCommand::DeleteObjects { .. }))
            ),
            "Route keeps Backspace"
        );
        let before = engine.revision();
        engine.apply(
            before,
            Operation::Layout(LayoutCommand::DeleteObjects {
                objects: sparksmith_core::layout::several::Objects {
                    tracks: vec![track.id],
                    ..Default::default()
                },
            }),
        )?;
        assert!(engine.project().tracks.iter().all(|t| t.id != track.id));
        engine.undo()?;
        assert!(engine.project().tracks.iter().any(|t| t.id == track.id));
        Ok(())
    }

    /// Route armed in Layout replaces Properties with the Route tool card;
    /// Done returns to the Properties card of the same selection. 3D shows
    /// no 2D tool card, and the route stays in progress after a refusal.
    #[test]
    fn route_shows_a_tool_card_only_in_layout() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(Some(r1), None, None);
        editor.on_tool("route", &engine);
        assert_eq!(editor.subject(), Subject::Tool);
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let shown = texts(&output);
        for label in [
            "Route",
            "Done",
            "Width",
            "Layer",
            "Net",
            "From the first pad",
        ] {
            assert!(
                shown.iter().any(|t| t == label),
                "{label} missing: {shown:?}"
            );
        }
        // The settings rows show the keys that step them (W and M are
        // past the first eight rows of the Keys list).
        for key in ["W", "M", "D"] {
            assert!(
                shown.iter().any(|t| t == key),
                "{key} chip missing: {shown:?}"
            );
        }
        // Not a placement section under the tool.
        assert!(!shown.iter().any(|t| t == "PLACEMENT"));
        assert!(click(&mut editor, &engine, &ctx, "Done")?.is_none());
        assert_eq!(editor.subject(), Subject::Properties);
        assert_eq!(editor.selected_instance(), Some(r1));
        editor.on_tool("route", &engine);
        editor.set_3d(true);
        assert_eq!(editor.subject(), Subject::Properties);
        assert!(!editor.has_view_menu());
        editor.set_3d(false);
        assert!(editor.has_view_menu());
        Ok(())
    }

    /// An armed tool shows a crosshair over the canvas; Select keeps the
    /// default pointer.
    #[test]
    fn an_armed_tool_shows_a_crosshair() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let hover = || vec![egui::Event::PointerMoved(Pos2::new(450.0, 350.0))];
        let cursor = |editor: &mut PcbEditor| {
            canvas_frame(editor, &engine, &ctx, hover());
            canvas_frame(editor, &engine, &ctx, hover())
                .0
                .platform_output
                .cursor_icon
        };
        assert_eq!(cursor(&mut editor), egui::CursorIcon::Default);
        for tool in ["route", "via", "fill"] {
            editor.on_tool(tool, &engine);
            assert_eq!(cursor(&mut editor), egui::CursorIcon::Crosshair, "{tool}");
        }
        editor.on_tool("select", &engine);
        assert_eq!(cursor(&mut editor), egui::CursorIcon::Default);
        Ok(())
    }

    /// A route segment the engine refuses leaves the route in progress
    /// (its start and the pill); a document change the route did not make
    /// ends it.
    #[test]
    fn a_refused_route_segment_keeps_the_route_in_progress()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        // The net of R1 pad 2 and R2 pad 1, as `routed_board` routes it.
        let net = engine
            .project()
            .net_of(sparksmith_core::Endpoint {
                instance: ids(&engine).0,
                terminal: sparksmith_core::TerminalId(2),
            })
            .map(|n| n.id)
            .ok_or("demo net")?;
        editor.on_tool("route", &engine);
        editor.net = Some(net);
        editor.route_start = Some([9.2, 8.0]);
        // Ignore: the plain step, which the engine refuses (Shove and
        // Walkaround stop at the board edge instead).
        editor.route.mode = sparksmith_core::layout::router::RouteMode::Ignore;
        let (output, _) = canvas_frame(&mut editor, &engine, &ctx, vec![]);
        // Each setting shows the key that steps it, from the keymap.
        let key = |text: &str, id: &str| crate::keys::labelled(&ctx, text, id);
        let pill = format!(
            "Routing {} · {} · {} · {} · {}",
            engine.project().net_name(net),
            key("0.3 mm", "route.width-next"),
            key("Top", "pcb.layer-1"),
            key("45°", "route.posture"),
            key("Ignore", "route.router-mode-next"),
        );
        assert!(
            pill.contains("0.3 mm (W)") && pill.contains("Top (1)"),
            "{pill}"
        );
        assert!(texts(&output).contains(&pill));
        // A click far outside the board is refused by the engine.
        let operation = {
            let click = |p: Pos2| {
                vec![
                    egui::Event::PointerMoved(p),
                    egui::Event::PointerButton {
                        pos: p,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: p,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            canvas_frame(&mut editor, &engine, &ctx, click(Pos2::new(5.0, 5.0)))
                .1
                .ok_or("no route requested")?
        };
        assert!(engine.apply(engine.revision(), operation).is_err());
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(editor.route_start, Some([9.2, 8.0]));
        // A change the route did not send ends the route.
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start: [9.2, 8.0],
                    end: [14.8, 8.0],
                    width: 0.3,
                    layer: Layer::Top.into(),
                },
            }),
        )?;
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        assert_eq!(editor.route_start, None);
        Ok(())
    }

    /// Locate selects the first part a finding names and frames it on the
    /// next Layout frame, without touching the document or the cached
    /// board; refs with nothing on the board locate nothing.
    #[test]
    fn locate_selects_and_frames_the_named_part() -> Result<(), Box<dyn std::error::Error>> {
        use crate::issues::Locate;
        let engine = shaped_board()?;
        let (_, r2) = ids(&engine);
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let cached = editor.board_pads.as_ptr();
        let revision = engine.revision();
        let pad = editor
            .board_pads
            .iter()
            .find(|b| b.placed.instance == r2)
            .map(|b| b.placed.pad.id)
            .ok_or("R2 pad")?;
        assert!(editor.locate(
            &engine,
            &[
                ObjectRef::Net { id: 999 },
                ObjectRef::Pad { instance: r2, pad }
            ]
        ));
        assert_eq!(editor.selected_instance(), Some(r2));
        let bounds = editor.frame_request.ok_or("no framing asked")?;
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        assert!(editor.frame_request.is_none());
        assert!(editor.zoom > 1.0);
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 700.0));
        let view = board_view(
            rect,
            engine.project().board_size.to_mm_f64(),
            editor.zoom,
            editor.pan,
            false,
        );
        let centre = [
            (bounds[0][0] + bounds[1][0]) / 2.0,
            (bounds[0][1] + bounds[1][1]) / 2.0,
        ];
        assert!((view.screen(centre) - rect.center()).length() < 0.5);
        assert_eq!(engine.revision(), revision);
        assert_eq!(editor.board_pads.as_ptr(), cached);
        assert!(!editor.locate(&engine, &[ObjectRef::Instance { id: 999 }]));
        assert!(!editor.locate(&engine, &[]));
        Ok(())
    }

    /// The card's issue slot counts the inspected object's Board issues
    /// from `project.issues`; the Board card counts the whole board.
    #[test]
    fn the_issue_slot_counts_the_objects_board_issues() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let (r1, _) = ids(&engine);
        let mut editor = PcbEditor::default();
        let board = editor.card(&engine).issues.ok_or("no board slot")?;
        let Ok(QueryResult::Issues(report)) = engine.query(Query::Issues {
            scope: IssueScope::Area {
                area: IssueArea::Board,
            },
        }) else {
            return Err("issues query refused".into());
        };
        assert_eq!(board.counts, report.counts);
        assert_eq!(board.label, "on this board");
        // Night round 3 (R3-2): the Board slot counts the whole board, so
        // its row lists the board's issues, highlighted net or not.
        assert!(board.whole);
        // The demo's net between R1 and R2 is unrouted: an Error on R1.
        editor.set_selection(Some(r1), None, None);
        let slot = editor.card(&engine).issues.ok_or("no placement slot")?;
        assert_eq!(slot.label, "on R1");
        assert!(!slot.whole);
        assert!(slot.counts.error >= 1, "{:?}", slot.counts);
        assert!(slot.counts.error <= board.counts.error);
        Ok(())
    }

    /// The view popover holds the layer and overlay toggles in Layout.
    #[test]
    fn the_view_popover_toggles_layers_without_document_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let run = |editor: &mut PcbEditor, events| {
            crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| editor.view_menu(ui),
            )
        };
        let output = run(&mut editor, vec![]);
        let at = output
            .shapes
            .iter()
            .find_map(|s| text_position(&s.shape, "Courtyard"))
            .ok_or("Courtyard toggle missing")?;
        for label in ["Top copper", "Show airwires", "View from bottom"] {
            assert!(texts(&output).iter().any(|t| t == label), "{label}");
        }
        run(
            &mut editor,
            vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!editor.layers.courtyard);
        Ok(())
    }

    /// PCB 2D's copper and silkscreen toggles and PCB 3D's layer view are
    /// one state: a change on either side shows on the other, and 3D-only
    /// layers stay 3D's.
    #[test]
    fn pcb_2d_and_3d_share_the_copper_and_silkscreen_toggles() {
        use crate::layer_view::ViewLayer;
        let mut editor = PcbEditor::default();
        editor.layers.copper_bottom = false;
        editor.layers.silk_top = false;
        let view = editor.layer_view();
        assert!(!view.visible(ViewLayer::Copper(sparksmith_core::CopperLayer::Bottom)));
        assert!(!view.visible(ViewLayer::Silkscreen(Layer::Top)));
        assert!(view.visible(ViewLayer::Copper(sparksmith_core::CopperLayer::Top)));
        let mut view = view;
        view.set(
            ViewLayer::Copper(sparksmith_core::CopperLayer::Bottom),
            true,
        );
        view.set(ViewLayer::Silkscreen(Layer::Bottom), false);
        view.set(ViewLayer::Mask(Layer::Top), false);
        editor.set_layer_view(view.clone());
        assert!(editor.layers.copper_bottom && !editor.layers.silk_bottom);
        assert!(!editor.layers.silk_top);
        assert_eq!(editor.layer_view(), view);
        // Only the shared toggles reach 2D.
        assert!(editor.layers.courtyard && editor.layers.holes);
    }

    #[test]
    fn pin_swap_mode_survives_background_fill_store() -> Result<(), Box<dyn std::error::Error>> {
        let showcase = Engine::showcase()?;
        let tree = sparksmith_core::format::encode_tree(&showcase.to_file())?;
        let opened =
            sparksmith_core::format::decode_tree(&tree, sparksmith_core::format::LoadMode::Full)?;
        let mut engine = Engine::from_file(opened)?;
        let mut editor = PcbEditor::default();
        editor.sync(&engine);
        editor.tool = Tool::PinSwap;

        let rev_before = engine.revision();
        assert!(engine.refill_stale()? > 0);
        assert!(engine.revision() > rev_before);
        assert!(engine.still_at(rev_before));

        // Background fill store bumps revision() without changing content_revision():
        // PinSwap tool must stay active (`PE-1`).
        editor.sync(&engine);
        assert!(
            matches!(editor.tool, Tool::PinSwap),
            "background fill store must not exit PinSwap mode"
        );
        Ok(())
    }
}
