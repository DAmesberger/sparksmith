//! The window's module, `view` (`docs/extension-surface.md`, slice S5a):
//! what the window shows (`view.context`), selecting in it (`view.select`)
//! and opening a workspace, sheet or PCB view in it (`view.open`).
//!
//! The entries are declared beside [`crate::Request`] like every other, so
//! the catalog and `surface.lock` hold them; the window runs them through
//! the [`WindowHost`] it hands the front door ([`crate::CallCx::window`]).
//! A host without a window (the CLI, headless MCP) answers
//! `host.unavailable`. `view.select` and `view.open` are of the Show class:
//! they change what the person sees, never the document, take no revision
//! and no undo step, and rebuild no geometry.
use crate::front::Error;
use crate::gate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::{DefinitionId, Engine, Id, ObjectRef, Project, SheetId};

/// The most objects one `view.select` names.
pub const MAX_SELECT: usize = 1024;

/// Minimum offscreen snapshot dimension (`view.render_snapshot`), pixels.
pub const MIN_SNAPSHOT_PX: u32 = 64;
/// Maximum offscreen snapshot dimension (`view.render_snapshot`), pixels.
pub const MAX_SNAPSHOT_PX: u32 = 1280;
/// Default offscreen snapshot width when omitted, pixels.
pub const DEFAULT_SNAPSHOT_WIDTH_PX: u32 = 800;
/// Default offscreen snapshot height when omitted, pixels.
pub const DEFAULT_SNAPSHOT_HEIGHT_PX: u32 = 600;

/// `view.context` takes nothing.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextParams {}

/// Select objects in the window, replacing the selection, and frame them,
/// in the shown workspace when it shows them, else in the one that does.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSelect", deny_unknown_fields)]
pub struct SelectParams {
    /// Project object ids: parts (the instance, or the symbol occurrence
    /// `component.place` returns), tracks, vias, fills, keepouts, wires,
    /// labels and sheet symbols. A designator given here ("U1") is read as
    /// one of `designators`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<Id>,
    /// Parts by designator ("U1", "r3"), compared case-insensitively.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub designators: Vec<String>,
    /// Objects by kind, as findings name them (a net, a pad, a sheet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<ObjectRef>,
}

/// Select objects in the window, replacing the selection, and frame them,
/// in the shown workspace when it shows them, else in the one that does.
/// (`view.select`'s parameters as sent, and its schema: an id may be a
/// designator.)
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawSelect {
    /// Project object ids: parts (the instance, or the symbol occurrence
    /// `component.place` returns), tracks, vias, fills, keepouts, wires,
    /// labels and sheet symbols. A designator given here ("U1") is read as
    /// one of `designators`.
    #[serde(default)]
    ids: Vec<IdOrName>,
    /// Parts by designator ("U1", "r3"), compared case-insensitively.
    #[serde(default)]
    designators: Vec<String>,
    /// Objects by kind, as findings name them (a net, a pad, a sheet).
    #[serde(default)]
    objects: Vec<ObjectRef>,
}

/// An object id, or a part's designator.
#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum IdOrName {
    Id(Id),
    Name(String),
}

impl TryFrom<RawSelect> for SelectParams {
    type Error = String;

    fn try_from(raw: RawSelect) -> Result<Self, String> {
        let mut params = Self {
            ids: Vec::with_capacity(raw.ids.len()),
            designators: raw.designators,
            objects: raw.objects,
        };
        for id in raw.ids {
            match id {
                IdOrName::Id(id) => params.ids.push(id),
                IdOrName::Name(name) => match name.trim().parse::<Id>() {
                    Ok(id) => params.ids.push(id),
                    Err(_) => params.designators.push(name),
                },
            }
        }
        Ok(params)
    }
}

/// Show a workspace: the PCB in its Layout or 3D view, a schematic sheet,
/// or the Component editor on a draft.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenParams {
    pub workspace: Workspace,
    /// PCB only: Layout (2D) or 3D. The view shown stays when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<PcbView>,
    /// Schematic only: the sheet to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<SheetId>,
    /// Component only: a component draft's lineage to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DefinitionId>,
}

/// The window's workspaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Workspace {
    Component,
    Schematic,
    Pcb,
}

/// The PCB workspace's three views of one design: Layout, Floorplan, and 3D.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum PcbView {
    #[serde(rename = "layout")]
    Layout,
    #[serde(rename = "floorplan")]
    Floorplan,
    #[serde(rename = "3d")]
    ThreeD,
}

/// Workspace targeted by `view.render_snapshot`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotWorkspace {
    Pcb,
    Schematic,
}

/// PCB display mode targeted by `view.render_snapshot`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum SnapshotMode {
    #[serde(rename = "layout")]
    Layout,
    #[serde(rename = "floorplan")]
    Floorplan,
    #[serde(rename = "3d")]
    ThreeD,
    #[serde(rename = "copper_xray")]
    CopperXray,
}

/// Camera viewpoint for `view.render_snapshot`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotCamera {
    Top,
    Bottom,
    Iso,
    Current,
}

/// Parameters for `view.render_snapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParams {
    pub workspace: SnapshotWorkspace,
    /// Optional PCB view mode (`layout`, `floorplan`, `3d`, or `copper_xray`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SnapshotMode>,
    /// Requested output width in pixels (clamped safely to `64..=1280`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_px: Option<u32>,
    /// Requested output height in pixels (clamped safely to `64..=1280`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_px: Option<u32>,
    /// Optional camera preset (`top`, `bottom`, `iso`, or `current`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<SnapshotCamera>,
    /// Optional schematic sheet selector (sheet name, 1-based page index such as
    /// `"2"`, or sheet ID). Defaults to page 1 when omitted; ignored for PCB views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// Overlay Set-of-Mark `[1]..[N]` net callout badges, `V1..Vk` via markers,
    /// and a board-edge mm coordinate ruler on 2D `layout` snapshots (returning
    /// the paired `som_legend` JSON mapping in the reply).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub som_overlay: bool,
    /// Optional list of net names to spotlight in 2D `layout` snapshots (dims
    /// all other copper to ~15% opacity and renders these nets at 100%
    /// brightness color-coded by layer with numbered via badges + mm ruler).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlight_nets: Vec<String>,
}

impl SnapshotParams {
    /// Return resolved `(width_px, height_px)` safely clamped to `64..=1280`.
    pub fn clamped_dimensions(&self) -> (u32, u32) {
        (
            self.width_px
                .unwrap_or(DEFAULT_SNAPSHOT_WIDTH_PX)
                .clamp(MIN_SNAPSHOT_PX, MAX_SNAPSHOT_PX),
            self.height_px
                .unwrap_or(DEFAULT_SNAPSHOT_HEIGHT_PX)
                .clamp(MIN_SNAPSHOT_PX, MAX_SNAPSHOT_PX),
        )
    }

    /// Return a copy whose `width_px` and `height_px` are populated and clamped
    /// safely to `64..=1280` pixels.
    pub fn clamped(&self) -> Self {
        let (w, h) = self.clamped_dimensions();
        Self {
            workspace: self.workspace,
            mode: self.mode,
            width_px: Some(w),
            height_px: Some(h),
            camera: self.camera,
            sheet: self.sheet.clone(),
            som_overlay: self.som_overlay,
            highlight_nets: self.highlight_nets.clone(),
        }
    }
}

/// Reply returned by `view.render_snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotReply {
    /// Base64-encoded PNG image payload.
    pub png_base64: String,
    pub width_px: u32,
    pub height_px: u32,
    /// Human-readable view descriptor (e.g. `"pcb:layout"`, `"pcb:3d"`, `"schematic"`).
    pub view: String,
    /// Machine-readable Set-of-Mark legend mapping `"[1]".."[N]"` net badges
    /// and `"V1".."Vk"` via badges to exact net/via metrics and coordinates
    /// (populated when `som_overlay` or `highlight_nets` is active in `layout` mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub som_legend: Option<serde_json::Value>,
    /// Name of the rendered schematic sheet (populated for `workspace: "schematic"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_name: Option<String>,
    /// 1-based page index of the rendered schematic sheet (populated for `workspace: "schematic"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_index: Option<usize>,
    /// Total number of printed schematic sheets (populated for `workspace: "schematic"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_count: Option<usize>,
}

/// Canonical headless offscreen renderer for `view.render_snapshot`.
///
/// Renders every workspace and mode natively in pure Rust without any GPU,
/// display server, or interactive window:
/// - `SnapshotWorkspace::Schematic` renders the active 2D schematic sheet via
///   [`sparksmith_solidcraft::snapshot::render_schematic_png_base64`].
/// - `SnapshotWorkspace::Pcb` renders `layout` (default when `mode` is omitted),
///   `floorplan`, `3d`, or `copper_xray` via
///   [`sparksmith_solidcraft::snapshot::render_project_snapshot_base64`].
///
/// Shared by CLI `stdio`, `agent-bench`, and the desktop app's offscreen
/// 2D schematic / copper X-ray / SoM paths so every host produces consistent
/// images and view labels.
pub fn render_headless_snapshot(
    project: &Project,
    params: &SnapshotParams,
) -> Result<SnapshotReply, Box<Error>> {
    use sparksmith_solidcraft::snapshot::{
        self, SnapshotCamera as RenderCamera, SnapshotMode as RenderMode, SnapshotOverlayOptions,
    };

    let (width_px, height_px) = params.clamped_dimensions();
    if params.workspace == SnapshotWorkspace::Schematic {
        let (png_base64, sheet_name, sheet_index, sheet_count) =
            snapshot::render_schematic_snapshot_base64(
                project,
                params.sheet.as_deref(),
                width_px,
                height_px,
            )
            .map_err(|why| match why {
                sparksmith_solidcraft::Error::Invalid(msg) => Box::new(gate::refusal(
                    "view.unknown_object",
                    "view.render_snapshot",
                    &msg,
                    "Pass a valid schematic sheet name, 1-based page index, or sheet ID.",
                )),
                other => Box::new(gate::refusal(
                    "host.unavailable",
                    "view.render_snapshot",
                    &format!("headless schematic snapshot render failed: {other}"),
                    "Ensure the project contains a valid schematic sheet and retry.",
                )),
            })?;
        return Ok(SnapshotReply {
            png_base64,
            width_px,
            height_px,
            view: "schematic".to_owned(),
            som_legend: None,
            sheet_name: Some(sheet_name),
            sheet_index: Some(sheet_index),
            sheet_count: Some(sheet_count),
        });
    }

    let mode = match params.mode {
        Some(SnapshotMode::CopperXray) => RenderMode::CopperXray,
        Some(SnapshotMode::Floorplan) => RenderMode::Floorplan,
        Some(SnapshotMode::ThreeD) => RenderMode::ThreeD,
        Some(SnapshotMode::Layout) | None => RenderMode::Layout,
    };
    let camera = match params.camera {
        Some(SnapshotCamera::Top) => RenderCamera::Top,
        Some(SnapshotCamera::Bottom) => RenderCamera::Bottom,
        Some(SnapshotCamera::Iso) => RenderCamera::Iso,
        Some(SnapshotCamera::Current) | None => match mode {
            RenderMode::ThreeD => RenderCamera::Iso,
            RenderMode::Layout | RenderMode::Floorplan | RenderMode::CopperXray => {
                RenderCamera::Top
            }
        },
    };
    let overlay = SnapshotOverlayOptions {
        som_overlay: params.som_overlay,
        highlight_nets: params.highlight_nets.clone(),
    };
    let (png_base64, som_legend) = snapshot::render_project_snapshot_base64(
        project, mode, camera, width_px, height_px, &overlay,
    )
    .map_err(|why| {
        Box::new(gate::refusal(
            "host.unavailable",
            "view.render_snapshot",
            &format!("headless offscreen snapshot render failed: {why}"),
            "Check that the project board outline is valid and retry.",
        ))
    })?;
    let view_label = match mode {
        RenderMode::CopperXray => "pcb:copper_xray",
        RenderMode::Floorplan => "pcb:floorplan",
        RenderMode::ThreeD => "pcb:3d",
        RenderMode::Layout => "pcb:layout",
    };
    Ok(SnapshotReply {
        png_base64,
        width_px,
        height_px,
        view: view_label.to_owned(),
        som_legend,
        sheet_name: None,
        sheet_index: None,
        sheet_count: None,
    })
}

/// What the window shows: `view.context`'s answer, and `view.open`'s.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Context {
    /// The project's revision now.
    pub revision: u64,
    pub workspace: Workspace,
    /// The PCB workspace's view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<PcbView>,
    /// The schematic sheet shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet: Option<Sheet>,
    /// The shown workspace's selection.
    pub selection: Vec<Selected>,
}

/// A sheet, with its name.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Sheet {
    pub id: SheetId,
    pub name: String,
}

/// One selected object, with the name a person reads (a designator, a net
/// name) where it has one.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Selected {
    #[serde(flatten)]
    pub object: ObjectRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Context {
    /// The context of a window showing `workspace` (with `view` and
    /// `sheet`) and selecting `selection` in `engine`'s project.
    pub fn new(
        engine: &Engine,
        workspace: Workspace,
        view: Option<PcbView>,
        sheet: Option<SheetId>,
        selection: Vec<ObjectRef>,
    ) -> Self {
        let project = engine.project();
        Self {
            revision: engine.revision(),
            workspace,
            view,
            sheet: sheet.and_then(|id| {
                project.sheet(id).map(|sheet| Sheet {
                    id,
                    name: sheet.name.clone(),
                })
            }),
            selection: selection
                .into_iter()
                .map(|object| Selected {
                    name: name_of(project, &object),
                    object,
                })
                .collect(),
        }
    }
}

fn name_of(project: &Project, object: &ObjectRef) -> Option<String> {
    match *object {
        ObjectRef::Instance { id } => project.instance(id).map(|i| i.designator.clone()),
        ObjectRef::Net { id } => project.net(id).map(|n| n.name.clone()),
        _ => None,
    }
}

/// What `view.select` selected.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Selection {
    /// Distinct requested objects present in the resulting selection.
    pub selected: usize,
    /// The workspace that shows them.
    pub workspace: Workspace,
    /// What the window now shows, exactly as in view.context.
    pub selection: Vec<Selected>,
    /// Requested objects absent from the resulting selection.
    pub unselected: Vec<ObjectRef>,
}

/// The window, as the front door reaches it. The desktop app gives one for
/// each call it runs; a host without a window gives none. Each call gets
/// the engine the call runs on, which is the window's.
pub trait WindowHost {
    /// Why the person holds the window now (typing, dragging, a dialog),
    /// when they do: anything but a read waits.
    fn busy(&self) -> Option<String>;
    /// What the window shows.
    fn context(&self, engine: &Engine) -> Context;
    /// Select and frame `objects`, every one of which exists.
    fn select(&mut self, engine: &Engine, objects: &[ObjectRef]) -> Result<(), Box<Error>>;
    /// Show what `params` names, already checked against `engine`.
    fn open(&mut self, engine: &Engine, params: &OpenParams) -> Result<Context, Box<Error>>;
    /// Show a workflow's card in the chat (`assist.offer`), already checked
    /// against the workflows lent to the session; answer the card's id. A
    /// window without a chat answers `host.unavailable`.
    fn offer(
        &mut self,
        engine: &Engine,
        offer: &crate::workflow::Offer,
    ) -> Result<String, Box<Error>> {
        let _ = (engine, offer);
        Err(unavailable("assist.offer"))
    }
    /// Show a question card in the chat (`assist.ask`), already checked;
    /// answer the card's id. The chat holds the call until the person
    /// answers and replies with their answers. A window without a chat
    /// answers `host.unavailable`.
    fn ask(&mut self, ask: &crate::workflow::ask::AskParams) -> Result<String, Box<Error>> {
        let _ = ask;
        Err(unavailable("assist.ask"))
    }
    /// Whether this host represents an interactive GUI window (`true` by
    /// default). Headless snapshot-only hosts override this to `false` so
    /// window-only commands (`view.context`, `view.select`, `view.open`,
    /// `assist.offer`, `assist.ask`) continue to answer `host.unavailable`
    /// while `view.render_snapshot` succeeds offscreen.
    fn has_window(&self) -> bool {
        true
    }
    /// Render an offscreen PNG snapshot of the requested workspace/view
    /// (`view.render_snapshot`). A host without offscreen snapshot support
    /// answers `host.unavailable`.
    fn render_snapshot(
        &mut self,
        _engine: &Engine,
        _params: &SnapshotParams,
    ) -> Result<SnapshotReply, Box<Error>> {
        Err(unavailable("view.render_snapshot"))
    }
}

/// A `view` request, as the front door runs it.
#[derive(Clone, Debug)]
pub enum Request {
    Context,
    Select(SelectParams),
    Open(OpenParams),
    RenderSnapshot(SnapshotParams),
    Offer(crate::workflow::entries::OfferParams),
    Ask(crate::workflow::ask::AskParams),
}

impl Request {
    /// The `view` request `request` is, if it is one.
    pub fn of(request: &crate::Request) -> Option<Self> {
        match request {
            crate::Request::ViewContext(_) => Some(Self::Context),
            crate::Request::ViewSelect(params) => Some(Self::Select(params.clone())),
            crate::Request::ViewOpen(params) => Some(Self::Open(params.clone())),
            crate::Request::ViewRenderSnapshot(params) => {
                Some(Self::RenderSnapshot(params.clone()))
            }
            crate::Request::Offer(params) => Some(Self::Offer(params.clone())),
            crate::Request::AskPerson(params) => Some(Self::Ask(params.clone())),
            _ => None,
        }
    }
}

/// Run `request` in `window`, or answer `host.unavailable` without one.
/// `workflows` are those lent to the session, which `assist.offer` checks
/// its workflow and inputs against.
pub fn run(
    window: Option<&mut dyn WindowHost>,
    engine: &Engine,
    workflows: Option<&[crate::workflow::Listed]>,
    entry: &str,
    request: Request,
) -> Result<serde_json::Value, Box<Error>> {
    let window = window.ok_or_else(|| unavailable(entry))?;
    if !matches!(request, Request::RenderSnapshot(_)) && !window.has_window() {
        return Err(unavailable(entry));
    }
    let value = match request {
        Request::Context => serde_json::to_value(window.context(engine)),
        Request::Select(params) => {
            let mut objects = objects(engine.project(), &params)?;
            let mut seen = std::collections::HashSet::new();
            objects.retain(|object| seen.insert(*object));
            window.select(engine, &objects)?;
            let context = window.context(engine);
            let shown: std::collections::HashSet<_> =
                context.selection.iter().map(|s| s.object).collect();
            let requested = objects.len();
            objects.retain(|object| !shown.contains(object));
            serde_json::to_value(Selection {
                selected: requested - objects.len(),
                workspace: context.workspace,
                selection: context.selection,
                unselected: objects,
            })
        }
        Request::Open(params) => {
            check_open(engine, &params)?;
            serde_json::to_value(window.open(engine, &params)?)
        }
        Request::RenderSnapshot(params) => {
            let clamped = params.clamped();
            serde_json::to_value(window.render_snapshot(engine, &clamped)?)
        }
        Request::Offer(params) => {
            let offer = check_offer(workflows, &params)?;
            let card = window.offer(engine, &offer)?;
            serde_json::to_value(crate::workflow::entries::OfferReply {
                card,
                missing: offer.missing,
            })
        }
        Request::Ask(params) => {
            params.check().map_err(|why| {
                refused(
                    "assist.ask",
                    entry,
                    &format!("{why}. Nothing was shown."),
                    "Fix the card and ask again.",
                )
            })?;
            let card = window.ask(&params)?;
            serde_json::to_value(crate::workflow::ask::AskReply {
                card,
                ..Default::default()
            })
        }
    };
    value.map_err(|e| refused("malformed_request", entry, &e.to_string(), "Report it."))
}

/// `assist.offer`'s card, checked against the lent workflows.
fn check_offer(
    workflows: Option<&[crate::workflow::Listed]>,
    params: &crate::workflow::entries::OfferParams,
) -> Result<crate::workflow::Offer, Box<Error>> {
    const ENTRY: &str = "assist.offer";
    let listed = workflows.ok_or_else(|| {
        refused(
            "assist.no_workflows",
            ENTRY,
            "this host lent no workflows to this session. Nothing was shown.",
            "Carry on in the conversation.",
        )
    })?;
    crate::workflow::Offer::from_params(listed, params).map_err(|why| {
        refused(
            "assist.offer",
            ENTRY,
            &format!("{why}. Nothing was shown."),
            "List the workflows with query assist.workflows and offer one by its id, with inputs it has.",
        )
    })
}

/// `view.*` without a window.
pub fn unavailable(entry: &str) -> Box<Error> {
    refused(
        "host.unavailable",
        entry,
        concat!(
            "this host has no window: it steers the ",
            sparksmith_core::product_name!(),
            " window, which mcp --live reaches. Nothing was changed."
        ),
        concat!(
            "Connect to the open window (",
            sparksmith_core::product_short_name!(),
            " mcp --live), or carry on without it."
        ),
    )
}

/// The objects `params` names, each checked to exist: ids resolved to
/// their kind.
pub fn objects(project: &Project, params: &SelectParams) -> Result<Vec<ObjectRef>, Box<Error>> {
    const ENTRY: &str = "view.select";
    let count = params
        .ids
        .len()
        .saturating_add(params.designators.len())
        .saturating_add(params.objects.len());
    if count == 0 || count > MAX_SELECT {
        return Err(refused(
            "malformed_request",
            ENTRY,
            &format!("it names {count} objects; name 1 to {MAX_SELECT}. Nothing was changed."),
            "Send ids, designators or objects.",
        ));
    }
    let mut out = Vec::with_capacity(count);
    for &id in &params.ids {
        let object = object_of(project, id).ok_or_else(|| {
            refused(
                "view.unknown_object",
                ENTRY,
                &format!(
                    "no part, symbol, track, via, fill, keepout, wire, label or sheet symbol has id {id}. Nothing was selected."
                ),
                &format!(
                    "Name parts by designator ({}), or read the ids with query project.inspect; name a net, pad or sheet in objects.",
                    known_designators(project)
                ),
            )
        })?;
        out.push(object);
    }
    for designator in &params.designators {
        let instance = project
            .instance_by_designator(designator.trim())
            .ok_or_else(|| {
                refused(
                    "view.unknown_object",
                    ENTRY,
                    &format!(
                        "no part has the designator {:?}. Nothing was selected.",
                        designator.chars().take(64).collect::<String>()
                    ),
                    &format!("Name one the project has: {}.", known_designators(project)),
                )
            })?;
        out.push(ObjectRef::Instance { id: instance.id });
    }
    for object in &params.objects {
        if !exists(project, object) {
            return Err(refused(
                "view.unknown_object",
                ENTRY,
                &format!(
                    "{} names nothing in the project. Nothing was selected.",
                    serde_json::to_string(object).unwrap_or_default()
                ),
                "Read the project again; the object may have been deleted.",
            ));
        }
        out.push(*object);
    }
    Ok(out)
}

/// Designators a refusal lists at most.
const LISTED_DESIGNATORS: usize = 10;

/// The project's designators, for a refusal: up to ten, then how many more.
fn known_designators(project: &Project) -> String {
    let all: Vec<&str> = project
        .instances
        .iter()
        .map(|i| i.designator.as_str())
        .collect();
    if all.is_empty() {
        return "the project has no parts yet".into();
    }
    let mut listed = all[..all.len().min(LISTED_DESIGNATORS)].join(", ");
    if all.len() > LISTED_DESIGNATORS {
        listed.push_str(&format!(" and {} more", all.len() - LISTED_DESIGNATORS));
    }
    listed
}

/// The object a project object id names. A symbol occurrence's id (what
/// `component.place` returns beside the instance) names its part.
pub fn object_of(project: &Project, id: Id) -> Option<ObjectRef> {
    if project.instance(id).is_some() {
        Some(ObjectRef::Instance { id })
    } else if let Some(occurrence) = project.occurrence(id) {
        Some(ObjectRef::Instance {
            id: occurrence.instance,
        })
    } else if project.tracks.iter().any(|t| t.id == id) {
        Some(ObjectRef::Track { id })
    } else if project.vias.iter().any(|v| v.id == id) {
        Some(ObjectRef::Via { id })
    } else if project.fills.iter().any(|f| f.id == id) {
        Some(ObjectRef::Fill { id })
    } else if project.keepouts.iter().any(|k| k.id == id) {
        Some(ObjectRef::Keepout { id })
    } else if project.board_text(id).is_some() {
        Some(ObjectRef::BoardText { id })
    } else if project.wire(id).is_some() {
        Some(ObjectRef::Wire { id })
    } else if project.label(id).is_some() {
        Some(ObjectRef::Label { id })
    } else if project.sheet_symbol(id).is_some() {
        Some(ObjectRef::SheetSymbol { id })
    } else {
        None
    }
}

/// Whether `object` names something in `project`. Kinds a window cannot
/// look up here (library objects, terminals) are left to its editors.
fn exists(project: &Project, object: &ObjectRef) -> bool {
    match *object {
        ObjectRef::Instance { id }
        | ObjectRef::Pad { instance: id, .. }
        | ObjectRef::Unit { instance: id, .. }
        | ObjectRef::Property { instance: id, .. } => project.instance(id).is_some(),
        ObjectRef::Net { id } => project.net(id).is_some(),
        ObjectRef::Sheet { sheet } => project.sheet(sheet).is_some(),
        ObjectRef::Label { id } => project.label(id).is_some(),
        ObjectRef::SheetSymbol { id } => project.sheet_symbol(id).is_some(),
        ObjectRef::Track { id }
        | ObjectRef::Via { id }
        | ObjectRef::Fill { id }
        | ObjectRef::Keepout { id }
        | ObjectRef::BoardText { id }
        | ObjectRef::Wire { id } => object_of(project, id) == Some(*object),
        _ => true,
    }
}

/// `view.open`'s parameters fit its workspace and name what exists.
fn check_open(engine: &Engine, params: &OpenParams) -> Result<(), Box<Error>> {
    const ENTRY: &str = "view.open";
    let misplaced = |field: &str, workspace: &str| {
        refused(
            "malformed_request",
            ENTRY,
            &format!("{field} belongs to the {workspace} workspace. Nothing was changed."),
            &format!("Send workspace: {workspace} with it, or leave {field} out."),
        )
    };
    if params.view.is_some() && params.workspace != Workspace::Pcb {
        return Err(misplaced("view", "pcb"));
    }
    if params.sheet.is_some() && params.workspace != Workspace::Schematic {
        return Err(misplaced("sheet", "schematic"));
    }
    if params.definition.is_some() && params.workspace != Workspace::Component {
        return Err(misplaced("definition", "component"));
    }
    if let Some(sheet) = params.sheet
        && engine.project().sheet(sheet).is_none()
    {
        return Err(refused(
            "view.unknown_object",
            ENTRY,
            &format!("the project has no sheet {sheet}. Nothing was changed."),
            "Read the sheets with query project.inspect.",
        ));
    }
    if let Some(definition) = params.definition
        && engine.drafts().get(definition).is_none()
    {
        return Err(refused(
            "view.not_a_draft",
            ENTRY,
            &format!(
                "{definition} is not a component draft of this project; opening a published one would draft it, which changes the project. Nothing was changed."
            ),
            "Draft it with apply first, or open one of the drafts project.inspect lists.",
        ));
    }
    Ok(())
}

fn refused(code: &str, entry: &str, why: &str, instead: &str) -> Box<Error> {
    Box::new(gate::refusal(code, entry, why, instead))
}

/// A window for tests: it keeps what it was asked to show.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct Fake {
    pub busy: Option<String>,
    pub workspace: Workspace,
    pub view: Option<PcbView>,
    pub sheet: Option<SheetId>,
    pub selection: Vec<ObjectRef>,
    /// The workflow cards shown, oldest first.
    pub offers: Vec<crate::workflow::Offer>,
    /// The question cards shown, oldest first.
    pub asks: Vec<crate::workflow::ask::AskParams>,
}

#[cfg(test)]
impl Fake {
    /// The PCB layout, nothing selected, the person not busy.
    pub fn idle() -> Self {
        Self {
            busy: None,
            workspace: Workspace::Pcb,
            view: Some(PcbView::Layout),
            sheet: None,
            selection: Vec::new(),
            offers: Vec::new(),
            asks: Vec::new(),
        }
    }
    /// Held by the person for `reason`, or idle.
    pub fn held(reason: Option<&str>) -> Self {
        Self {
            busy: reason.map(str::to_owned),
            ..Self::idle()
        }
    }
}

#[cfg(test)]
impl WindowHost for Fake {
    fn busy(&self) -> Option<String> {
        self.busy.clone()
    }
    fn context(&self, engine: &Engine) -> Context {
        Context::new(
            engine,
            self.workspace,
            self.view,
            self.sheet,
            self.selection.clone(),
        )
    }
    fn select(&mut self, _: &Engine, objects: &[ObjectRef]) -> Result<(), Box<Error>> {
        self.selection = objects.to_vec();
        Ok(())
    }
    fn offer(&mut self, _: &Engine, offer: &crate::workflow::Offer) -> Result<String, Box<Error>> {
        self.offers.push(offer.clone());
        Ok(format!("card-{}", self.offers.len()))
    }
    fn ask(&mut self, ask: &crate::workflow::ask::AskParams) -> Result<String, Box<Error>> {
        self.asks.push(ask.clone());
        Ok(format!("question-{}", self.asks.len()))
    }
    fn open(&mut self, engine: &Engine, params: &OpenParams) -> Result<Context, Box<Error>> {
        self.workspace = params.workspace;
        self.view = (params.workspace == Workspace::Pcb)
            .then(|| params.view.or(self.view).unwrap_or(PcbView::Layout));
        self.sheet = params
            .sheet
            .filter(|_| params.workspace == Workspace::Schematic);
        Ok(self.context(engine))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::front::{Call, CallCx, NoOne, Surface};
    use crate::gate::{Grant, Mode, Principal};
    use crate::session::Session;
    use serde_json::json;

    struct SnapshotWindow {
        inner: Fake,
        last_params: Option<SnapshotParams>,
    }

    impl WindowHost for SnapshotWindow {
        fn busy(&self) -> Option<String> {
            self.inner.busy()
        }
        fn context(&self, engine: &Engine) -> Context {
            self.inner.context(engine)
        }
        fn select(&mut self, engine: &Engine, objects: &[ObjectRef]) -> Result<(), Box<Error>> {
            self.inner.select(engine, objects)
        }
        fn open(&mut self, engine: &Engine, params: &OpenParams) -> Result<Context, Box<Error>> {
            self.inner.open(engine, params)
        }
        fn render_snapshot(
            &mut self,
            _engine: &Engine,
            params: &SnapshotParams,
        ) -> Result<SnapshotReply, Box<Error>> {
            self.last_params = Some(params.clone());
            let (width_px, height_px) = params.clamped_dimensions();
            let view = match (params.workspace, params.mode) {
                (SnapshotWorkspace::Schematic, _) => "schematic".to_owned(),
                (SnapshotWorkspace::Pcb, Some(SnapshotMode::Floorplan)) => {
                    "pcb:floorplan".to_owned()
                }
                (SnapshotWorkspace::Pcb, Some(SnapshotMode::ThreeD)) => "pcb:3d".to_owned(),
                (SnapshotWorkspace::Pcb, Some(SnapshotMode::CopperXray)) => {
                    "pcb:copper_xray".to_owned()
                }
                (SnapshotWorkspace::Pcb, _) => "pcb:layout".to_owned(),
            };
            let som_legend = if params.som_overlay || !params.highlight_nets.is_empty() {
                Some(json!({
                    "nets": { "[1]": { "net_name": "SIG1" } },
                    "vias": {}
                }))
            } else {
                None
            };
            Ok(SnapshotReply {
                png_base64: "iVBORw0KGgo=".to_owned(),
                width_px,
                height_px,
                view,
                som_legend,
                sheet_name: None,
                sheet_index: None,
                sheet_count: None,
            })
        }
    }

    fn make_call(params: serde_json::Value) -> Call {
        Call {
            entry: "view.render_snapshot".to_owned(),
            params,
            project: None,
            expected_revision: None,
            dry_run: false,
            confirm: None,
            turn: None,
            job: false,
        }
    }

    #[test]
    fn snapshot_params_clamp_dimensions_safely_to_64_through_1280() {
        let too_small = SnapshotParams {
            workspace: SnapshotWorkspace::Pcb,
            mode: Some(SnapshotMode::Layout),
            width_px: Some(0),
            height_px: Some(32),
            camera: Some(SnapshotCamera::Top),
            sheet: None,
            som_overlay: false,
            highlight_nets: Vec::new(),
        };
        assert_eq!(too_small.clamped_dimensions(), (64, 64));

        let too_large = SnapshotParams {
            workspace: SnapshotWorkspace::Pcb,
            mode: Some(SnapshotMode::ThreeD),
            width_px: Some(4096),
            height_px: Some(2048),
            camera: Some(SnapshotCamera::Iso),
            sheet: None,
            som_overlay: true,
            highlight_nets: vec!["USB_DP".to_owned()],
        };
        assert_eq!(too_large.clamped_dimensions(), (1280, 1280));
        let clamped_large = too_large.clamped();
        assert!(clamped_large.som_overlay);
        assert_eq!(clamped_large.highlight_nets, vec!["USB_DP".to_owned()]);

        let defaults = SnapshotParams {
            workspace: SnapshotWorkspace::Schematic,
            mode: None,
            width_px: None,
            height_px: None,
            camera: None,
            sheet: Some("Power".to_owned()),
            som_overlay: false,
            highlight_nets: Vec::new(),
        };
        assert_eq!(
            defaults.clamped_dimensions(),
            (DEFAULT_SNAPSHOT_WIDTH_PX, DEFAULT_SNAPSHOT_HEIGHT_PX)
        );
        assert_eq!(defaults.clamped().sheet.as_deref(), Some("Power"));
    }

    #[test]
    fn headless_schematic_snapshot_supports_multi_sheet_selector_and_metadata()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut engine = Engine::demo()?;
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::AddSheet {
                    name: Some("Power".into()),
                    paper: None,
                    orientation: None,
                },
            ),
        )?;
        let project = engine.project();

        // Default page 1 when `sheet` is omitted.
        let p1 = render_headless_snapshot(
            project,
            &SnapshotParams {
                workspace: SnapshotWorkspace::Schematic,
                mode: None,
                width_px: Some(320),
                height_px: Some(240),
                camera: None,
                sheet: None,
                som_overlay: false,
                highlight_nets: Vec::new(),
            },
        )
        .map_err(|e| format!("page 1 snapshot failed: {}", e.message))?;
        assert_eq!(p1.view, "schematic");
        assert_eq!(p1.sheet_name.as_deref(), Some("Sheet 1"));
        assert_eq!(p1.sheet_index, Some(1));
        assert_eq!(p1.sheet_count, Some(2));

        // Sheet 2 by name.
        let by_name = render_headless_snapshot(
            project,
            &SnapshotParams {
                workspace: SnapshotWorkspace::Schematic,
                mode: None,
                width_px: Some(320),
                height_px: Some(240),
                camera: None,
                sheet: Some("Power".to_owned()),
                som_overlay: false,
                highlight_nets: Vec::new(),
            },
        )
        .map_err(|e| format!("sheet 2 by name failed: {}", e.message))?;
        assert_eq!(by_name.sheet_name.as_deref(), Some("Power"));
        assert_eq!(by_name.sheet_index, Some(2));
        assert_eq!(by_name.sheet_count, Some(2));
        assert_ne!(p1.png_base64, by_name.png_base64);

        // Sheet 2 by 1-based index.
        let by_index = render_headless_snapshot(
            project,
            &SnapshotParams {
                workspace: SnapshotWorkspace::Schematic,
                mode: None,
                width_px: Some(320),
                height_px: Some(240),
                camera: None,
                sheet: Some("2".to_owned()),
                som_overlay: false,
                highlight_nets: Vec::new(),
            },
        )
        .map_err(|e| format!("sheet 2 by index failed: {}", e.message))?;
        assert_eq!(by_index.sheet_name.as_deref(), Some("Power"));
        assert_eq!(by_index.sheet_index, Some(2));
        assert_eq!(by_index.sheet_count, Some(2));
        assert_eq!(by_index.png_base64, by_name.png_base64);

        // Unknown sheet returns a clean refusal naming available sheets.
        let Err(err) = render_headless_snapshot(
            project,
            &SnapshotParams {
                workspace: SnapshotWorkspace::Schematic,
                mode: None,
                width_px: Some(320),
                height_px: Some(240),
                camera: None,
                sheet: Some("DoesNotExist".to_owned()),
                som_overlay: false,
                highlight_nets: Vec::new(),
            },
        ) else {
            return Err("expected refusal for unknown schematic sheet".into());
        };
        assert_eq!(err.code, "view.unknown_object");
        assert!(
            err.message.contains("Sheet 1") && err.message.contains("Power"),
            "refusal should list available sheets, got: {}",
            err.message
        );
        Ok(())
    }

    #[test]
    fn render_snapshot_returns_host_unavailable_headless_and_on_default_window_host()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::new(Engine::demo()?);
        let grant = Grant::new(Mode::AskEveryTime, []);
        let rev_before = session.engine().revision();

        // 1. Headless (window: None) -> clean host.unavailable refusal.
        let Err(err) = session.call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker: &mut NoOne,
                verbose: false,
                window: None,
            },
            make_call(json!({"workspace": "pcb", "mode": "layout"})),
        ) else {
            return Err("expected host.unavailable headless".into());
        };
        assert_eq!(err.code, "host.unavailable");

        // 2. WindowHost without render_snapshot override -> default impl returns host.unavailable.
        let mut fake = Fake::idle();
        let Err(err) = session.call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker: &mut NoOne,
                verbose: false,
                window: Some(&mut fake),
            },
            make_call(json!({"workspace": "pcb", "mode": "3d", "camera": "iso"})),
        ) else {
            return Err("expected host.unavailable on default WindowHost".into());
        };
        assert_eq!(err.code, "host.unavailable");

        // 3. WindowHost with render_snapshot override receives clamped dimensions and succeeds.
        let mut host = SnapshotWindow {
            inner: Fake::idle(),
            last_params: None,
        };
        let reply = session
            .call(
                CallCx {
                    who: Principal::RemoteAgent {
                        grant: &grant,
                        client: "test",
                    },
                    asker: &mut NoOne,
                    verbose: false,
                    window: Some(&mut host),
                },
                make_call(json!({
                    "workspace": "pcb",
                    "mode": "floorplan",
                    "width_px": 16,
                    "height_px": 9999,
                    "camera": "top"
                })),
            )
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(reply["width_px"], 64);
        assert_eq!(reply["height_px"], 1280);
        assert_eq!(reply["view"], "pcb:floorplan");
        assert_eq!(reply["png_base64"], "iVBORw0KGgo=");
        assert_eq!(host.last_params.as_ref().and_then(|p| p.width_px), Some(64));
        assert_eq!(
            host.last_params.as_ref().and_then(|p| p.height_px),
            Some(1280)
        );
        // 4. `copper_xray` mode dispatches cleanly with `"pcb:copper_xray"` view label.
        let xray_reply = session
            .call(
                CallCx {
                    who: Principal::RemoteAgent {
                        grant: &grant,
                        client: "test",
                    },
                    asker: &mut NoOne,
                    verbose: false,
                    window: Some(&mut host),
                },
                make_call(json!({
                    "workspace": "pcb",
                    "mode": "copper_xray",
                    "width_px": 800,
                    "height_px": 600
                })),
            )
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(xray_reply["view"], "pcb:copper_xray");
        assert_eq!(
            host.last_params.as_ref().and_then(|p| p.mode),
            Some(SnapshotMode::CopperXray)
        );
        assert_eq!(session.engine().revision(), rev_before);
        Ok(())
    }

    #[test]
    fn plan_sample_placements_runs_read_only_through_front_door()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::new(Engine::demo()?);
        let grant = Grant::new(Mode::AskEveryTime, []);
        let rev_before = session.engine().revision();

        let reply = session
            .call(
                CallCx {
                    who: Principal::RemoteAgent {
                        grant: &grant,
                        client: "test",
                    },
                    asker: &mut NoOne,
                    verbose: false,
                    window: None,
                },
                Call {
                    entry: "plan.sample_placements".to_owned(),
                    params: json!({"batch_size": 32, "num_steps": 8, "seed": 3}),
                    project: None,
                    expected_revision: None,
                    dry_run: false,
                    confirm: None,
                    turn: None,
                    job: false,
                },
            )
            .map_err(|e| format!("{e:?}"))?;

        assert_eq!(reply["revision"], rev_before);
        assert_eq!(reply["batch_evaluated"], 32);
        assert_eq!(reply["flow_steps"], 8);
        assert_eq!(reply["used_l5_model"], false);
        let options = reply["options"]
            .as_array()
            .ok_or("expected options array")?;
        assert_eq!(options.len(), 3);
        assert_eq!(session.engine().revision(), rev_before);
        Ok(())
    }
}
