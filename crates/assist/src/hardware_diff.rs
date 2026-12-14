//! Pure 4-Way Hardware Diff engine comparing two [`sparksmith_core::Project`]
//! snapshots across Schematic/Nets, Placement (Δmm), Copper (Tracks & Vias),
//! and BOM (`#forbid(unsafe_code)`, deterministic `BTreeMap`/`BTreeSet` order).
use serde::{Deserialize, Serialize};
use sparksmith_core::completeness;
use sparksmith_core::ids::{Endpoint, Id};
use sparksmith_core::instances;
use sparksmith_core::model::board::{BoardShape, SolvedBoard, flatten as flatten_outline};
use sparksmith_core::model::{CopperLayer, Layer, Population, Project};
use std::collections::{BTreeMap, BTreeSet};

/// Position delta tolerance (1 µm = 0.001 mm) below which a placement is
/// treated as unchanged.
const POS_EPS_MM: f64 = 1e-3;
/// Rotation delta tolerance (0.01 deg) below which rotation is unchanged.
const ROT_EPS_DEG: f64 = 1e-2;
/// Quantization step for copper matching: 1 µm (`1_000` nm).
const COPPER_QUANT_PER_MM: f64 = 1_000.0;

/// Change classification shared across all 4 diff views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffStatus {
    Added,
    Removed,
    Modified,
    Unchanged,
}

impl DiffStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Removed => "Removed",
            Self::Modified => "Modified",
            Self::Unchanged => "Unchanged",
        }
    }

    pub fn is_changed(self) -> bool {
        self != Self::Unchanged
    }
}

/// Optional focus target on the 2D diff canvas when a row is clicked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiffFocus {
    /// Center point in board millimetres, if located on the PCB.
    pub point_mm: Option<[f64; 2]>,
    /// Optional component designator to highlight.
    pub designator: Option<String>,
    /// Optional net name to highlight.
    pub net_name: Option<String>,
}

/// Summary counters for tab badges and header display.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareDiffSummary {
    pub schematic_added: usize,
    pub schematic_removed: usize,
    pub schematic_modified: usize,
    pub nets_added: usize,
    pub nets_removed: usize,
    pub nets_modified: usize,
    pub placement_added: usize,
    pub placement_removed: usize,
    pub placement_moved: usize,
    pub tracks_added: usize,
    pub tracks_removed: usize,
    pub vias_added: usize,
    pub vias_removed: usize,
    pub bom_added: usize,
    pub bom_removed: usize,
    pub bom_modified: usize,
}

impl HardwareDiffSummary {
    pub fn schematic_changes(&self) -> usize {
        self.schematic_added
            + self.schematic_removed
            + self.schematic_modified
            + self.nets_added
            + self.nets_removed
            + self.nets_modified
    }

    pub fn placement_changes(&self) -> usize {
        self.placement_added + self.placement_removed + self.placement_moved
    }

    pub fn copper_changes(&self) -> usize {
        self.tracks_added + self.tracks_removed + self.vias_added + self.vias_removed
    }

    pub fn bom_changes(&self) -> usize {
        self.bom_added + self.bom_removed + self.bom_modified
    }

    pub fn total_changes(&self) -> usize {
        self.schematic_changes()
            + self.placement_changes()
            + self.copper_changes()
            + self.bom_changes()
    }
}

/// Complete 4-way diff between `before` (baseline) and `after` (current/target).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HardwareDiff {
    pub before_name: String,
    pub after_name: String,
    pub summary: HardwareDiffSummary,
    pub schematic: SchematicDiff,
    pub placement: PlacementDiff,
    pub copper: CopperDiff,
    pub bom: BomDiff,
}

// --- Tab 1: Schematic / Nets ---

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SchematicDiff {
    pub components: Vec<ComponentDiff>,
    pub nets: Vec<NetDiff>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComponentDiff {
    pub designator: String,
    pub status: DiffStatus,
    pub before_summary: Option<String>,
    pub after_summary: Option<String>,
    pub changes: Vec<String>,
    pub focus_mm: Option<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetDiff {
    pub name: String,
    pub status: DiffStatus,
    pub before_terminals: Vec<String>,
    pub after_terminals: Vec<String>,
    pub added_terminals: Vec<String>,
    pub removed_terminals: Vec<String>,
    pub focus_mm: Option<[f64; 2]>,
}

// --- Tab 2: Placement (Δmm) ---

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlacementDiff {
    pub entries: Vec<PlacementDelta>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlacementDelta {
    pub designator: String,
    pub status: DiffStatus,
    pub before_pos_mm: Option<[f64; 2]>,
    pub after_pos_mm: Option<[f64; 2]>,
    pub before_rot_deg: Option<f64>,
    pub after_rot_deg: Option<f64>,
    pub before_layer: Option<String>,
    pub after_layer: Option<String>,
    pub dx_mm: f64,
    pub dy_mm: f64,
    pub drot_deg: f64,
    pub layer_changed: bool,
}

impl PlacementDelta {
    pub fn focus_point(&self) -> Option<[f64; 2]> {
        self.after_pos_mm.or(self.before_pos_mm)
    }
}

// --- Tab 3: Copper (Tracks & Vias) ---

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CopperDiff {
    pub tracks: Vec<TrackDiff>,
    pub vias: Vec<ViaDiff>,
    pub per_net_layer: Vec<CopperNetLayerSummary>,
    /// Board outline bounding box `[min_x, min_y, max_x, max_y]` in mm.
    pub bounds_mm: [f64; 4],
    /// Outer board outline polygon in mm for 2D vector canvas rendering.
    pub board_outline_mm: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackDiff {
    pub status: DiffStatus,
    pub net_name: String,
    pub layer: String,
    pub start_mm: [f64; 2],
    pub end_mm: [f64; 2],
    pub width_mm: f64,
}

impl TrackDiff {
    pub fn midpoint_mm(&self) -> [f64; 2] {
        [
            0.5 * (self.start_mm[0] + self.end_mm[0]),
            0.5 * (self.start_mm[1] + self.end_mm[1]),
        ]
    }

    pub fn length_mm(&self) -> f64 {
        let dx = self.end_mm[0] - self.start_mm[0];
        let dy = self.end_mm[1] - self.start_mm[1];
        (dx * dx + dy * dy).sqrt()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViaDiff {
    pub status: DiffStatus,
    pub net_name: String,
    pub pos_mm: [f64; 2],
    pub diameter_mm: f64,
    pub drill_mm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CopperNetLayerSummary {
    pub net_name: String,
    pub layer: String,
    pub added_tracks: usize,
    pub removed_tracks: usize,
    pub unchanged_tracks: usize,
    pub added_vias: usize,
    pub removed_vias: usize,
    pub length_delta_mm: f64,
    pub focus_mm: Option<[f64; 2]>,
}

// --- Tab 4: BOM ---

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BomDiff {
    pub rows: Vec<BomDiffRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BomDiffRow {
    pub key: String,
    pub status: DiffStatus,
    pub designators: Vec<String>,
    pub before_qty: u32,
    pub after_qty: u32,
    pub qty_delta: i32,
    pub before_value: String,
    pub after_value: String,
    pub before_footprint: String,
    pub after_footprint: String,
    pub before_mpn: String,
    pub after_mpn: String,
    pub before_dnp: bool,
    pub after_dnp: bool,
    pub focus_designator: Option<String>,
    pub focus_mm: Option<[f64; 2]>,
}

/// Compute a complete 4-way hardware diff between `before` (baseline) and
/// `after` (current/target) [`Project`] snapshots.
pub fn diff_projects(before: &Project, after: &Project) -> HardwareDiff {
    let before_places = placement_positions_by_designator(before);
    let after_places = placement_positions_by_designator(after);

    let schematic = diff_schematic(before, after, &before_places, &after_places);
    let placement = diff_placement(before, after);
    let copper = diff_copper(before, after);
    let bom = diff_bom(before, after, &before_places, &after_places);

    let mut summary = HardwareDiffSummary::default();
    for c in &schematic.components {
        match c.status {
            DiffStatus::Added => summary.schematic_added += 1,
            DiffStatus::Removed => summary.schematic_removed += 1,
            DiffStatus::Modified => summary.schematic_modified += 1,
            DiffStatus::Unchanged => {}
        }
    }
    for n in &schematic.nets {
        match n.status {
            DiffStatus::Added => summary.nets_added += 1,
            DiffStatus::Removed => summary.nets_removed += 1,
            DiffStatus::Modified => summary.nets_modified += 1,
            DiffStatus::Unchanged => {}
        }
    }
    for p in &placement.entries {
        match p.status {
            DiffStatus::Added => summary.placement_added += 1,
            DiffStatus::Removed => summary.placement_removed += 1,
            DiffStatus::Modified => summary.placement_moved += 1,
            DiffStatus::Unchanged => {}
        }
    }
    for t in &copper.tracks {
        match t.status {
            DiffStatus::Added => summary.tracks_added += 1,
            DiffStatus::Removed => summary.tracks_removed += 1,
            DiffStatus::Modified | DiffStatus::Unchanged => {}
        }
    }
    for v in &copper.vias {
        match v.status {
            DiffStatus::Added => summary.vias_added += 1,
            DiffStatus::Removed => summary.vias_removed += 1,
            DiffStatus::Modified | DiffStatus::Unchanged => {}
        }
    }
    for r in &bom.rows {
        match r.status {
            DiffStatus::Added => summary.bom_added += 1,
            DiffStatus::Removed => summary.bom_removed += 1,
            DiffStatus::Modified => summary.bom_modified += 1,
            DiffStatus::Unchanged => {}
        }
    }

    HardwareDiff {
        before_name: before.name.clone(),
        after_name: after.name.clone(),
        summary,
        schematic,
        placement,
        copper,
        bom,
    }
}

fn placement_positions_by_designator(project: &Project) -> BTreeMap<String, [f64; 2]> {
    let des_by_id: BTreeMap<Id, &str> = project
        .instances
        .iter()
        .map(|i| (i.id, i.designator.as_str()))
        .collect();
    let mut map = BTreeMap::new();
    for p in &project.placements {
        if let Some(&des) = des_by_id.get(&p.instance) {
            map.insert(des.to_owned(), p.position_mm());
        }
    }
    map
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InstanceSnapshot {
    component_name: String,
    footprint_name: String,
    mpn: String,
    value_text: String,
    dnp: bool,
}

impl InstanceSnapshot {
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.component_name.is_empty() {
            parts.push(self.component_name.clone());
        }
        if !self.value_text.is_empty() {
            parts.push(self.value_text.clone());
        }
        if !self.footprint_name.is_empty() {
            parts.push(self.footprint_name.clone());
        }
        if !self.mpn.is_empty() {
            parts.push(self.mpn.clone());
        }
        if self.dnp {
            parts.push("DNP".to_owned());
        }
        parts.join(" · ")
    }
}

fn instance_snapshots(project: &Project) -> BTreeMap<String, InstanceSnapshot> {
    let mut out = BTreeMap::new();
    for inst in &project.instances {
        let component_name = project
            .library
            .component(inst.component)
            .map(|c| c.meta.name.clone())
            .unwrap_or_else(|| format!("comp#{}", inst.component.id.0));
        let footprint_name = instances::resolve(&project.library, inst)
            .ok()
            .and_then(|r| r.physical)
            .map(|p| p.footprint.meta.name.clone())
            .unwrap_or_default();
        let purchasing = completeness::purchasing(project, inst);
        let mpn = purchasing.mpn.unwrap_or_default();
        let value_text = completeness::instance(project, inst.id)
            .ok()
            .map(|rep| {
                rep.properties
                    .iter()
                    // The value as core formats it for people ("100 nF",
                    // "Red"), never its internal form.
                    .filter_map(|f| {
                        let text = f.text.as_deref().filter(|t| !t.trim().is_empty())?;
                        Some(format!("{}: {text}", f.label))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let dnp = inst.population == Population::NotPopulated;
        out.insert(
            inst.designator.clone(),
            InstanceSnapshot {
                component_name,
                footprint_name,
                mpn,
                value_text,
                dnp,
            },
        );
    }
    out
}

fn format_endpoint(project: &Project, ep: Endpoint) -> String {
    let des = project
        .instance(ep.instance)
        .map(|i| i.designator.as_str())
        .unwrap_or("?");
    let term_name = project
        .instance(ep.instance)
        .and_then(|inst| project.library.component(inst.component))
        .and_then(|comp| {
            comp.definition
                .terminals
                .iter()
                .find(|t| t.id == ep.terminal)
                .map(|t| t.name.as_str())
        });
    match term_name {
        Some(name) if !name.is_empty() => format!("{des}.{name}"),
        _ => format!("{des}.{}", ep.terminal.0),
    }
}

/// Whether `ep` is marked no-connect on its instance: a decision that it
/// stays unconnected, so it is no connection.
fn no_connect(project: &Project, ep: Endpoint) -> bool {
    project
        .instance(ep.instance)
        .is_some_and(|i| i.no_connect.contains(&ep.terminal))
}

/// Each net's connected terminals by net name. A no-connect terminal is no
/// connection, and an automatically named net (`N<id>`) with fewer than
/// two terminals connects nothing, so neither is listed: an unconnected
/// pin of an added part is not a new net.
fn net_terminals_by_name(project: &Project) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for net in &project.nets {
        let terminals: BTreeSet<String> = net
            .terminals
            .iter()
            .filter(|&&ep| !no_connect(project, ep))
            .map(|&ep| format_endpoint(project, ep))
            .collect();
        if terminals.is_empty() || (sparksmith_core::nets::auto_named(net) && terminals.len() < 2) {
            continue;
        }
        map.entry(net.name.clone()).or_default().extend(terminals);
    }
    map
}

fn net_focus_point(
    project: &Project,
    net_name: &str,
    places: &BTreeMap<String, [f64; 2]>,
) -> Option<[f64; 2]> {
    let net = project.nets.iter().find(|n| n.name == net_name)?;
    if let Some(track) = project.tracks.iter().find(|t| t.net == net.id) {
        let s = track.start_mm();
        let e = track.end_mm();
        return Some([0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])]);
    }
    for ep in &net.terminals {
        if let Some(inst) = project.instance(ep.instance)
            && let Some(&pos) = places.get(&inst.designator)
        {
            return Some(pos);
        }
    }
    None
}

fn diff_schematic(
    before: &Project,
    after: &Project,
    before_places: &BTreeMap<String, [f64; 2]>,
    after_places: &BTreeMap<String, [f64; 2]>,
) -> SchematicDiff {
    let before_insts = instance_snapshots(before);
    let after_insts = instance_snapshots(after);
    let all_des: BTreeSet<String> = before_insts
        .keys()
        .chain(after_insts.keys())
        .cloned()
        .collect();

    let mut components = Vec::new();
    for des in all_des {
        let focus_mm = after_places
            .get(&des)
            .or_else(|| before_places.get(&des))
            .copied();
        match (before_insts.get(&des), after_insts.get(&des)) {
            (None, Some(a)) => components.push(ComponentDiff {
                designator: des,
                status: DiffStatus::Added,
                before_summary: None,
                after_summary: Some(a.summary()),
                changes: vec!["Added component".into()],
                focus_mm,
            }),
            (Some(b), None) => components.push(ComponentDiff {
                designator: des,
                status: DiffStatus::Removed,
                before_summary: Some(b.summary()),
                after_summary: None,
                changes: vec!["Removed component".into()],
                focus_mm,
            }),
            (Some(b), Some(a)) => {
                let mut changes = Vec::new();
                if b.component_name != a.component_name {
                    changes.push(format!(
                        "Component: {} -> {}",
                        b.component_name, a.component_name
                    ));
                }
                if b.footprint_name != a.footprint_name {
                    changes.push(format!(
                        "Footprint: {} -> {}",
                        b.footprint_name, a.footprint_name
                    ));
                }
                if b.value_text != a.value_text {
                    changes.push(format!("Value: {} -> {}", b.value_text, a.value_text));
                }
                if b.mpn != a.mpn {
                    changes.push(format!("MPN: {} -> {}", b.mpn, a.mpn));
                }
                if b.dnp != a.dnp {
                    changes.push(format!(
                        "Population: {} -> {}",
                        if b.dnp { "DNP" } else { "Fitted" },
                        if a.dnp { "DNP" } else { "Fitted" }
                    ));
                }
                let status = if changes.is_empty() {
                    DiffStatus::Unchanged
                } else {
                    DiffStatus::Modified
                };
                components.push(ComponentDiff {
                    designator: des,
                    status,
                    before_summary: Some(b.summary()),
                    after_summary: Some(a.summary()),
                    changes,
                    focus_mm,
                });
            }
            (None, None) => {}
        }
    }

    let before_nets = net_terminals_by_name(before);
    let after_nets = net_terminals_by_name(after);
    let all_nets: BTreeSet<String> = before_nets
        .keys()
        .chain(after_nets.keys())
        .cloned()
        .collect();

    let mut nets = Vec::new();
    for name in all_nets {
        let focus_mm = net_focus_point(after, &name, after_places)
            .or_else(|| net_focus_point(before, &name, before_places));
        match (before_nets.get(&name), after_nets.get(&name)) {
            (None, Some(a)) => {
                let after_list: Vec<String> = a.iter().cloned().collect();
                nets.push(NetDiff {
                    name,
                    status: DiffStatus::Added,
                    before_terminals: Vec::new(),
                    after_terminals: after_list.clone(),
                    added_terminals: after_list,
                    removed_terminals: Vec::new(),
                    focus_mm,
                });
            }
            (Some(b), None) => {
                let before_list: Vec<String> = b.iter().cloned().collect();
                nets.push(NetDiff {
                    name,
                    status: DiffStatus::Removed,
                    before_terminals: before_list.clone(),
                    after_terminals: Vec::new(),
                    added_terminals: Vec::new(),
                    removed_terminals: before_list,
                    focus_mm,
                });
            }
            (Some(b), Some(a)) => {
                let added_terminals: Vec<String> = a.difference(b).cloned().collect();
                let removed_terminals: Vec<String> = b.difference(a).cloned().collect();
                let status = if added_terminals.is_empty() && removed_terminals.is_empty() {
                    DiffStatus::Unchanged
                } else {
                    DiffStatus::Modified
                };
                nets.push(NetDiff {
                    name,
                    status,
                    before_terminals: b.iter().cloned().collect(),
                    after_terminals: a.iter().cloned().collect(),
                    added_terminals,
                    removed_terminals,
                    focus_mm,
                });
            }
            (None, None) => {}
        }
    }

    SchematicDiff { components, nets }
}

fn layer_label(layer: Layer) -> &'static str {
    match layer {
        Layer::Top => "Top",
        Layer::Bottom => "Bottom",
    }
}

/// Normalize angular delta into `(-180.0, 180.0]`.
pub fn shortest_angle_delta_deg(before_deg: f64, after_deg: f64) -> f64 {
    let mut d = (after_deg - before_deg) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    if d.abs() < 1e-9 { 0.0 } else { d }
}

fn diff_placement(before: &Project, after: &Project) -> PlacementDiff {
    let map_placements = |project: &Project| -> BTreeMap<String, ([f64; 2], f64, Layer)> {
        let des_by_id: BTreeMap<Id, &str> = project
            .instances
            .iter()
            .map(|i| (i.id, i.designator.as_str()))
            .collect();
        let mut map = BTreeMap::new();
        for p in &project.placements {
            if let Some(&des) = des_by_id.get(&p.instance) {
                map.insert(des.to_owned(), (p.position_mm(), p.rotation_deg(), p.layer));
            }
        }
        map
    };

    let bp = map_placements(before);
    let ap = map_placements(after);
    let all: BTreeSet<String> = bp.keys().chain(ap.keys()).cloned().collect();

    let mut entries = Vec::new();
    for designator in all {
        match (bp.get(&designator), ap.get(&designator)) {
            (None, Some(&(pos, rot, layer))) => entries.push(PlacementDelta {
                designator,
                status: DiffStatus::Added,
                before_pos_mm: None,
                after_pos_mm: Some(pos),
                before_rot_deg: None,
                after_rot_deg: Some(rot),
                before_layer: None,
                after_layer: Some(layer_label(layer).to_owned()),
                dx_mm: 0.0,
                dy_mm: 0.0,
                drot_deg: 0.0,
                layer_changed: false,
            }),
            (Some(&(pos, rot, layer)), None) => entries.push(PlacementDelta {
                designator,
                status: DiffStatus::Removed,
                before_pos_mm: Some(pos),
                after_pos_mm: None,
                before_rot_deg: Some(rot),
                after_rot_deg: None,
                before_layer: Some(layer_label(layer).to_owned()),
                after_layer: None,
                dx_mm: 0.0,
                dy_mm: 0.0,
                drot_deg: 0.0,
                layer_changed: false,
            }),
            (Some(&(b_pos, b_rot, b_layer)), Some(&(a_pos, a_rot, a_layer))) => {
                let dx = a_pos[0] - b_pos[0];
                let dy = a_pos[1] - b_pos[1];
                let drot = shortest_angle_delta_deg(b_rot, a_rot);
                let layer_changed = b_layer != a_layer;
                let moved =
                    dx.abs() >= POS_EPS_MM || dy.abs() >= POS_EPS_MM || drot.abs() >= ROT_EPS_DEG;
                let status = if moved || layer_changed {
                    DiffStatus::Modified
                } else {
                    DiffStatus::Unchanged
                };
                entries.push(PlacementDelta {
                    designator,
                    status,
                    before_pos_mm: Some(b_pos),
                    after_pos_mm: Some(a_pos),
                    before_rot_deg: Some(b_rot),
                    after_rot_deg: Some(a_rot),
                    before_layer: Some(layer_label(b_layer).to_owned()),
                    after_layer: Some(layer_label(a_layer).to_owned()),
                    dx_mm: dx,
                    dy_mm: dy,
                    drot_deg: drot,
                    layer_changed,
                });
            }
            (None, None) => {}
        }
    }

    PlacementDiff { entries }
}

fn q_mm(v: f64) -> i64 {
    (v * COPPER_QUANT_PER_MM).round() as i64
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TrackKey {
    net: String,
    layer: CopperLayer,
    p0: [i64; 2],
    p1: [i64; 2],
    width_q: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ViaKey {
    net: String,
    pos: [i64; 2],
    drill_q: i64,
    diameter_q: i64,
}

fn net_names_by_id(project: &Project) -> BTreeMap<Id, String> {
    project
        .nets
        .iter()
        .map(|n| (n.id, n.name.clone()))
        .collect()
}

fn board_outline_polygon_mm(project: &Project) -> Vec<[f64; 2]> {
    let solved = match &project.board_shape {
        BoardShape::Rectangle => SolvedBoard::rectangle(project.board_size),
        BoardShape::Sketch(sk) => sk.solved.clone(),
    };
    let pts: Vec<[f64; 2]> = flatten_outline(&solved.outer, 0.1);
    if pts.len() >= 3 {
        pts
    } else {
        let [w, h] = project.board_size_mm();
        vec![[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]]
    }
}

fn diff_copper(before: &Project, after: &Project) -> CopperDiff {
    let b_nets = net_names_by_id(before);
    let a_nets = net_names_by_id(after);

    let canonical_track_key = |net: &str, layer: CopperLayer, s: [f64; 2], e: [f64; 2], w: f64| {
        let a = [q_mm(s[0]), q_mm(s[1])];
        let b = [q_mm(e[0]), q_mm(e[1])];
        let (p0, p1) = if a <= b { (a, b) } else { (b, a) };
        TrackKey {
            net: net.to_owned(),
            layer,
            p0,
            p1,
            width_q: q_mm(w),
        }
    };

    let mut before_track_counts: BTreeMap<TrackKey, usize> = BTreeMap::new();
    for t in &before.tracks {
        let net = b_nets.get(&t.net).map(String::as_str).unwrap_or("?");
        let k = canonical_track_key(net, t.layer, t.start_mm(), t.end_mm(), t.width_mm());
        *before_track_counts.entry(k).or_insert(0) += 1;
    }

    let mut after_track_counts: BTreeMap<TrackKey, usize> = BTreeMap::new();
    for t in &after.tracks {
        let net = a_nets.get(&t.net).map(String::as_str).unwrap_or("?");
        let k = canonical_track_key(net, t.layer, t.start_mm(), t.end_mm(), t.width_mm());
        *after_track_counts.entry(k).or_insert(0) += 1;
    }

    let mut tracks = Vec::new();
    let mut matched_before = before_track_counts.clone();
    for t in &after.tracks {
        let net = a_nets.get(&t.net).cloned().unwrap_or_else(|| "?".into());
        let k = canonical_track_key(&net, t.layer, t.start_mm(), t.end_mm(), t.width_mm());
        let status = if let Some(cnt) = matched_before.get_mut(&k)
            && *cnt > 0
        {
            *cnt -= 1;
            DiffStatus::Unchanged
        } else {
            DiffStatus::Added
        };
        tracks.push(TrackDiff {
            status,
            net_name: net,
            layer: t.layer.name(),
            start_mm: t.start_mm(),
            end_mm: t.end_mm(),
            width_mm: t.width_mm(),
        });
    }

    let mut matched_after = after_track_counts;
    for t in &before.tracks {
        let net = b_nets.get(&t.net).cloned().unwrap_or_else(|| "?".into());
        let k = canonical_track_key(&net, t.layer, t.start_mm(), t.end_mm(), t.width_mm());
        if let Some(cnt) = matched_after.get_mut(&k)
            && *cnt > 0
        {
            *cnt -= 1;
        } else {
            tracks.push(TrackDiff {
                status: DiffStatus::Removed,
                net_name: net,
                layer: t.layer.name(),
                start_mm: t.start_mm(),
                end_mm: t.end_mm(),
                width_mm: t.width_mm(),
            });
        }
    }

    let make_via_key = |net: &str, pos: [f64; 2], drill: f64, diameter: f64| ViaKey {
        net: net.to_owned(),
        pos: [q_mm(pos[0]), q_mm(pos[1])],
        drill_q: q_mm(drill),
        diameter_q: q_mm(diameter),
    };

    let mut before_via_counts: BTreeMap<ViaKey, usize> = BTreeMap::new();
    for v in &before.vias {
        let net = b_nets.get(&v.net).map(String::as_str).unwrap_or("?");
        *before_via_counts
            .entry(make_via_key(
                net,
                v.position_mm(),
                v.drill_mm(),
                v.diameter_mm(),
            ))
            .or_insert(0) += 1;
    }
    let mut after_via_counts: BTreeMap<ViaKey, usize> = BTreeMap::new();
    for v in &after.vias {
        let net = a_nets.get(&v.net).map(String::as_str).unwrap_or("?");
        *after_via_counts
            .entry(make_via_key(
                net,
                v.position_mm(),
                v.drill_mm(),
                v.diameter_mm(),
            ))
            .or_insert(0) += 1;
    }

    let mut vias = Vec::new();
    let mut matched_b_vias = before_via_counts;
    for v in &after.vias {
        let net = a_nets.get(&v.net).cloned().unwrap_or_else(|| "?".into());
        let k = make_via_key(&net, v.position_mm(), v.drill_mm(), v.diameter_mm());
        let status = if let Some(cnt) = matched_b_vias.get_mut(&k)
            && *cnt > 0
        {
            *cnt -= 1;
            DiffStatus::Unchanged
        } else {
            DiffStatus::Added
        };
        vias.push(ViaDiff {
            status,
            net_name: net,
            pos_mm: v.position_mm(),
            diameter_mm: v.diameter_mm(),
            drill_mm: v.drill_mm(),
        });
    }
    let mut matched_a_vias = after_via_counts;
    for v in &before.vias {
        let net = b_nets.get(&v.net).cloned().unwrap_or_else(|| "?".into());
        let k = make_via_key(&net, v.position_mm(), v.drill_mm(), v.diameter_mm());
        if let Some(cnt) = matched_a_vias.get_mut(&k)
            && *cnt > 0
        {
            *cnt -= 1;
        } else {
            vias.push(ViaDiff {
                status: DiffStatus::Removed,
                net_name: net,
                pos_mm: v.position_mm(),
                diameter_mm: v.diameter_mm(),
                drill_mm: v.drill_mm(),
            });
        }
    }

    // Build per-(net, layer) rollups.
    let mut rollups: BTreeMap<(String, String), CopperNetLayerSummary> = BTreeMap::new();
    for t in &tracks {
        let entry = rollups
            .entry((t.net_name.clone(), t.layer.clone()))
            .or_insert_with(|| CopperNetLayerSummary {
                net_name: t.net_name.clone(),
                layer: t.layer.clone(),
                added_tracks: 0,
                removed_tracks: 0,
                unchanged_tracks: 0,
                added_vias: 0,
                removed_vias: 0,
                length_delta_mm: 0.0,
                focus_mm: None,
            });
        match t.status {
            DiffStatus::Added => {
                entry.added_tracks += 1;
                entry.length_delta_mm += t.length_mm();
                entry.focus_mm.get_or_insert_with(|| t.midpoint_mm());
            }
            DiffStatus::Removed => {
                entry.removed_tracks += 1;
                entry.length_delta_mm -= t.length_mm();
                entry.focus_mm.get_or_insert_with(|| t.midpoint_mm());
            }
            DiffStatus::Unchanged | DiffStatus::Modified => {
                entry.unchanged_tracks += 1;
                entry.focus_mm.get_or_insert_with(|| t.midpoint_mm());
            }
        }
    }
    for v in &vias {
        if v.status == DiffStatus::Unchanged {
            continue;
        }
        let entry = rollups
            .entry((v.net_name.clone(), "Vias".to_owned()))
            .or_insert_with(|| CopperNetLayerSummary {
                net_name: v.net_name.clone(),
                layer: "Vias".to_owned(),
                added_tracks: 0,
                removed_tracks: 0,
                unchanged_tracks: 0,
                added_vias: 0,
                removed_vias: 0,
                length_delta_mm: 0.0,
                focus_mm: None,
            });
        match v.status {
            DiffStatus::Added => entry.added_vias += 1,
            DiffStatus::Removed => entry.removed_vias += 1,
            _ => {}
        }
        entry.focus_mm.get_or_insert(v.pos_mm);
    }

    let board_outline_mm = board_outline_polygon_mm(after);
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut include = |p: [f64; 2]| {
        if p[0].is_finite() && p[1].is_finite() {
            min_x = min_x.min(p[0]);
            min_y = min_y.min(p[1]);
            max_x = max_x.max(p[0]);
            max_y = max_y.max(p[1]);
        }
    };
    for &p in &board_outline_mm {
        include(p);
    }
    for t in &tracks {
        include(t.start_mm);
        include(t.end_mm);
    }
    for v in &vias {
        include(v.pos_mm);
    }
    let bounds_mm = if min_x.is_finite() && max_x.is_finite() {
        [min_x, min_y, max_x, max_y]
    } else {
        let size = after.board_size_mm();
        [0.0, 0.0, size[0].max(10.0), size[1].max(10.0)]
    };

    CopperDiff {
        tracks,
        vias,
        per_net_layer: rollups.into_values().collect(),
        bounds_mm,
        board_outline_mm,
    }
}

#[derive(Clone, Debug, Default)]
struct BomGroupSnapshot {
    designators: Vec<String>,
    qty: u32,
    value: String,
    footprint: String,
    mpn: String,
    dnp: bool,
}

fn bom_snapshot_by_key(project: &Project) -> BTreeMap<String, BomGroupSnapshot> {
    let mut out = BTreeMap::new();
    let Ok(report) = completeness::bom(project) else {
        return out;
    };
    for line in report.lines {
        let footprint = line
            .footprint
            .and_then(|fp| project.library.footprint(fp))
            .map(|f| f.meta.name.clone())
            .unwrap_or_default();
        let value = line
            .values
            .iter()
            .map(|v| format!("{} {}", v.label, v.text))
            .collect::<Vec<_>>()
            .join(", ");
        let mpn = line.mpn.unwrap_or_default();
        let dnp = !line.fitted;
        let key = line
            .designators
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{mpn}|{footprint}|{value}"));
        out.insert(
            key,
            BomGroupSnapshot {
                designators: line.designators,
                qty: line.quantity,
                value,
                footprint,
                mpn,
                dnp,
            },
        );
    }
    out
}

fn diff_bom(
    before: &Project,
    after: &Project,
    before_places: &BTreeMap<String, [f64; 2]>,
    after_places: &BTreeMap<String, [f64; 2]>,
) -> BomDiff {
    let b_map = bom_snapshot_by_key(before);
    let a_map = bom_snapshot_by_key(after);
    let keys: BTreeSet<String> = b_map.keys().chain(a_map.keys()).cloned().collect();

    let mut rows = Vec::new();
    for key in keys {
        match (b_map.get(&key), a_map.get(&key)) {
            (None, Some(a)) => {
                let focus_des = a.designators.first().cloned();
                let focus_mm = focus_des
                    .as_deref()
                    .and_then(|d| after_places.get(d).copied());
                rows.push(BomDiffRow {
                    key,
                    status: DiffStatus::Added,
                    designators: a.designators.clone(),
                    before_qty: 0,
                    after_qty: a.qty,
                    qty_delta: a.qty as i32,
                    before_value: String::new(),
                    after_value: a.value.clone(),
                    before_footprint: String::new(),
                    after_footprint: a.footprint.clone(),
                    before_mpn: String::new(),
                    after_mpn: a.mpn.clone(),
                    before_dnp: false,
                    after_dnp: a.dnp,
                    focus_designator: focus_des,
                    focus_mm,
                });
            }
            (Some(b), None) => {
                let focus_des = b.designators.first().cloned();
                let focus_mm = focus_des
                    .as_deref()
                    .and_then(|d| before_places.get(d).copied());
                rows.push(BomDiffRow {
                    key,
                    status: DiffStatus::Removed,
                    designators: b.designators.clone(),
                    before_qty: b.qty,
                    after_qty: 0,
                    qty_delta: -(b.qty as i32),
                    before_value: b.value.clone(),
                    after_value: String::new(),
                    before_footprint: b.footprint.clone(),
                    after_footprint: String::new(),
                    before_mpn: b.mpn.clone(),
                    after_mpn: String::new(),
                    before_dnp: b.dnp,
                    after_dnp: false,
                    focus_designator: focus_des,
                    focus_mm,
                });
            }
            (Some(b), Some(a)) => {
                let mut all_des: BTreeSet<String> = b
                    .designators
                    .iter()
                    .chain(a.designators.iter())
                    .cloned()
                    .collect();
                let designators: Vec<String> = std::mem::take(&mut all_des).into_iter().collect();
                let focus_des = a
                    .designators
                    .first()
                    .or_else(|| b.designators.first())
                    .cloned();
                let focus_mm = focus_des.as_deref().and_then(|d| {
                    after_places
                        .get(d)
                        .or_else(|| before_places.get(d))
                        .copied()
                });
                let changed = b.qty != a.qty
                    || b.value != a.value
                    || b.footprint != a.footprint
                    || b.mpn != a.mpn
                    || b.dnp != a.dnp;
                rows.push(BomDiffRow {
                    key,
                    status: if changed {
                        DiffStatus::Modified
                    } else {
                        DiffStatus::Unchanged
                    },
                    designators,
                    before_qty: b.qty,
                    after_qty: a.qty,
                    qty_delta: (a.qty as i32) - (b.qty as i32),
                    before_value: b.value.clone(),
                    after_value: a.value.clone(),
                    before_footprint: b.footprint.clone(),
                    after_footprint: a.footprint.clone(),
                    before_mpn: b.mpn.clone(),
                    after_mpn: a.mpn.clone(),
                    before_dnp: b.dnp,
                    after_dnp: a.dnp,
                    focus_designator: focus_des,
                    focus_mm,
                });
            }
            (None, None) => {}
        }
    }

    BomDiff { rows }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::model::{CopperLayer, Track, Via, ViaFill, ViaSpan};

    /// Beta.2 QA BUG-S2-10: component rows show field values as people
    /// read them ("Resistance: 10 kΩ"), never Rust's debug form
    /// (`Quantity { si: … }`, `Enum(ChoiceId(6))`).
    #[test]
    fn component_rows_show_values_for_people() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let p = engine.project();
        let diff = diff_projects(p, p);
        let summaries: Vec<&str> = diff
            .schematic
            .components
            .iter()
            .filter_map(|c| c.after_summary.as_deref())
            .collect();
        assert!(!summaries.is_empty());
        for summary in &summaries {
            for internal in ["Quantity", "Enum(", "ChoiceId", "si:", "{", "Some("] {
                assert!(
                    !summary.contains(internal),
                    "internal form {internal:?} in {summary:?}"
                );
            }
        }
        assert!(
            summaries.iter().any(|s| s.contains(": ")),
            "some field value is shown: {summaries:?}"
        );
        Ok(())
    }

    /// Beta.2 QA BUG-S2-10: a no-connect pin and an automatically named
    /// net with one pin connect nothing, so neither shows up as a new net
    /// or a new connection.
    #[test]
    fn unconnected_pins_are_not_new_nets() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let before = engine.project().clone();
        let mut after = before.clone();
        let lone = *after
            .nets
            .iter()
            .find_map(|n| n.terminals.first())
            .ok_or("a net with a terminal")?;
        // A one-pin net nobody named.
        let id = 990_001;
        after.nets.push(sparksmith_core::model::Net {
            id,
            name: sparksmith_core::nets::default_name(id),
            terminals: vec![lone],
        });
        // A named net with a connected pin and a no-connect pin.
        let named = 990_002;
        let mut pins = after
            .nets
            .iter()
            .flat_map(|n| n.terminals.iter().copied())
            .filter(|t| *t != lone);
        let (a, b) = (pins.next().ok_or("pin a")?, pins.next().ok_or("pin b")?);
        after.nets.push(sparksmith_core::model::Net {
            id: named,
            name: "QA_SIG".into(),
            terminals: vec![a, b],
        });
        if let Some(instance) = after.instances.iter_mut().find(|i| i.id == b.instance) {
            instance.no_connect.insert(b.terminal);
        }
        let diff = diff_projects(&before, &after);
        let auto = sparksmith_core::nets::default_name(id);
        assert!(
            diff.schematic.nets.iter().all(|n| n.name != auto),
            "{:?}",
            diff.schematic.nets
        );
        let sig = diff
            .schematic
            .nets
            .iter()
            .find(|n| n.name == "QA_SIG")
            .ok_or("the named net is listed")?;
        assert_eq!(sig.status, DiffStatus::Added);
        assert_eq!(sig.after_terminals, vec![format_endpoint(&after, a)]);
        Ok(())
    }

    #[test]
    fn identical_projects_report_zero_changes_across_all_four_tabs()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let p = engine.project();
        let diff = diff_projects(p, p);
        assert_eq!(diff.summary.total_changes(), 0);
        assert!(
            diff.schematic
                .components
                .iter()
                .all(|c| !c.status.is_changed())
        );
        assert!(
            diff.placement
                .entries
                .iter()
                .all(|p| !p.status.is_changed())
        );
        assert!(diff.copper.tracks.iter().all(|t| !t.status.is_changed()));
        assert!(diff.bom.rows.iter().all(|r| !r.status.is_changed()));
        Ok(())
    }

    #[test]
    fn placement_copper_schematic_and_bom_deltas_are_computed_accurately()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let before = engine.project().clone();
        let mut after = before.clone();

        // 1. Move & rotate first placement by (+2.5 mm, -1.25 mm, +90 deg).
        let moved_des = {
            let p = after.placements.first_mut().ok_or("placement")?;
            let pos = p.position_mm();
            p.position =
                sparksmith_core::units::PointNm::from_mm_f64_rounded([pos[0] + 2.5, pos[1] - 1.25])
                    .unwrap_or(p.position);
            p.rotation_mdeg = sparksmith_core::units::Angle::from_degrees_f64_rounded(
                (p.rotation_deg() + 90.0) % 360.0,
            )
            .unwrap_or(p.rotation_mdeg);
            let inst_id = p.instance;
            after
                .instance(inst_id)
                .map(|i| i.designator.clone())
                .ok_or("instance")?
        };

        // 2. Mark first instance DNP -> updates both Schematic and BOM!
        if let Some(inst) = after.instances.first_mut() {
            inst.population = Population::NotPopulated;
        }

        // 3. Add a new track and a new via on the first net, remove one existing track if present.
        let net_id = after.nets.first().map(|n| n.id).ok_or("net")?;
        after.tracks.push(Track {
            id: 99_001,
            net: net_id,
            start: sparksmith_core::units::PointNm::from_mm_f64_rounded([10.0, 10.0])
                .unwrap_or_default(),
            end: sparksmith_core::units::PointNm::from_mm_f64_rounded([20.0, 10.0])
                .unwrap_or_default(),
            width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.25)
                .unwrap_or(sparksmith_core::units::Nm::ZERO),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        after.vias.push(Via {
            id: 99_002,
            net: net_id,
            position: sparksmith_core::units::PointNm::from_mm_f64_rounded([20.0, 10.0])
                .unwrap_or_default(),
            drill_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)
                .unwrap_or(sparksmith_core::units::Nm::ZERO),
            diameter_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.6)
                .unwrap_or(sparksmith_core::units::Nm::ZERO),
            span: ViaSpan::Through,
            tenting: sparksmith_core::model::ViaTenting::None,
            fill: ViaFill::None,
            backdrill: None,
            locked: false,
        });

        let diff = diff_projects(&before, &after);
        assert!(diff.summary.placement_moved >= 1);
        let moved_entry = diff
            .placement
            .entries
            .iter()
            .find(|e| e.designator == moved_des)
            .ok_or("moved entry")?;
        assert_eq!(moved_entry.status, DiffStatus::Modified);
        assert!((moved_entry.dx_mm - 2.5).abs() < 1e-6);
        assert!((moved_entry.dy_mm + 1.25).abs() < 1e-6);
        assert!((moved_entry.drot_deg - 90.0).abs() < 1e-6);

        assert_eq!(diff.summary.tracks_added, 1);
        assert_eq!(diff.summary.vias_added, 1);
        assert!(diff.summary.schematic_modified >= 1);
        assert!(diff.summary.bom_changes() >= 1);
        Ok(())
    }

    #[test]
    fn shortest_angle_delta_wraps_cleanly() {
        assert!((shortest_angle_delta_deg(350.0, 10.0) - 20.0).abs() < 1e-9);
        assert!((shortest_angle_delta_deg(10.0, 350.0) + 20.0).abs() < 1e-9);
        assert!((shortest_angle_delta_deg(0.0, 180.0) - 180.0).abs() < 1e-9);
    }
}
