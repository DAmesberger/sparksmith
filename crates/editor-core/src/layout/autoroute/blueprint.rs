//! Blueprint-Aware SparkRoute 2.0 (`crates/editor-core/src/layout/autoroute/blueprint.rs`).
//!
//! Strictly obeys `core-modules`: reads `crate::layout::blocks` and
//! `crate::model::*` only (never `crate::plan`). Fully deterministic
//! (`BTreeMap`/`BTreeSet`, nanometre-consistent ordering).
//!
//! Two-pass integration into `AutorouteStage::LocalBlocks`:
//! - **Pass 3a (`commit_exact_blueprints`):** Transforms every block's (and
//!   linked instance's) internal blueprint via `resolve_world_blueprint`, snaps
//!   endpoints (`<= 0.5 mm`) to matching live member pads, checks
//!   `!adds_drc_defect` and keepouts, commits exact reference tracks & vias at
//!   the blueprint's width and layer, and records them in
//!   [`ProtectedBlueprintCopper`].
//! - **Pass 3b (`build_blueprint_guides`):** For any blueprint track route
//!   blocked by a live obstacle or shifted pad, produces a high-affinity
//!   [`BlueprintNetGuide`] (`preferred_layer`, `preferred_width_mm`,
//!   `polyline`, `corridor_half_width_mm`) merged into `FloorplanGuidance` so
//!   Tier 1 `connect_pad_pair` mimics the reference geometry and width while
//!   legally dodging obstacles.
use super::connect::{adds_drc_defect, drc_defect_counts};
use crate::geometry::{
    Bounds, Point, distance, polygon_contains, polyline_polygon_distance, segment_distance,
};
use crate::ids::Id;
use crate::layout::blocks::{WorldBlockBlueprint, pad_to_net_id, resolve_world_blueprint};
use crate::layout::{placed_keepouts, placed_pads};
use crate::model::block::BlueprintRouteKind;
use crate::model::board::flatten;
use crate::model::fill::KeepoutLayers;
use crate::model::{CopperLayer, Project, Track, Via, ViaFill, ViaSpan};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum pad-snap tolerance (mm) for Pass 3a exact blueprint commit.
const EXACT_SNAP_TOL_MM: f64 = 0.5;

/// Maximum deviation (mm) for a fallback-routed track to count as `guided`
/// rather than `deviated` in [`BlockBlueprintAdherence`].
const GUIDED_MAX_DEV_MM: f64 = 3.0;

/// Per-block blueprint adherence summary attached to [`super::diagnostics::RouteDiagnostics`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BlockBlueprintAdherence {
    pub block_id: Id,
    pub block_name: String,
    pub routes_total: usize,
    pub routes_exact: usize,
    pub routes_guided: usize,
    pub routes_deviated: usize,
    pub max_deviation_mm: f64,
}

/// Foreign-net barrier derived from a blueprint `Keepout` or `Pour` polygon.
#[derive(Clone, Debug)]
pub struct BlueprintBarrier {
    pub block_id: Id,
    pub layer: CopperLayer,
    pub polygon: Vec<Point>,
    pub bounds: Bounds,
    /// Nets allowed inside this polygon (`empty` for net-agnostic `Keepout`;
    /// `[net]` for `Pour` or net-tagged `Keepout`).
    pub member_nets: BTreeSet<Id>,
    pub kind: BlueprintRouteKind,
}

/// High-affinity routing guide for Pass 3b blueprint mimicry when exact commit
/// in Pass 3a is obstructed by a live obstacle or shifted pad.
#[derive(Clone, Debug)]
pub struct BlueprintNetGuide {
    pub block_id: Id,
    pub net: Id,
    pub preferred_layer: CopperLayer,
    pub preferred_width_mm: f64,
    pub polyline: Vec<Point>,
    pub corridor_half_width_mm: f64,
    /// Local bounding region around the guide where off-guide portals receive
    /// the `3.0x` off-guide penalty.
    pub region_bounds: Bounds,
}

/// Resolved world-space blueprints and foreign barriers across all blocks on the board.
#[derive(Clone, Debug, Default)]
pub struct WorldBlueprintPlan {
    pub blocks: Vec<WorldBlockBlueprint>,
    pub barriers: Vec<BlueprintBarrier>,
}

impl WorldBlueprintPlan {
    /// Resolve every block's (template or linked instance) blueprint into world coordinates.
    pub fn from_project(project: &Project) -> Self {
        let mut blocks = Vec::new();
        let mut barriers = Vec::new();
        for blk in &*project.blocks {
            let Some(world) = resolve_world_blueprint(project, blk) else {
                continue;
            };
            for route in &world.routes {
                if matches!(
                    route.kind,
                    BlueprintRouteKind::Keepout | BlueprintRouteKind::Pour
                ) && route.points.len() >= 3
                    && let Some(bounds) = Bounds::of(route.points.iter().copied())
                {
                    let mut member_nets = BTreeSet::new();
                    if let Some(net) = route.net {
                        member_nets.insert(net);
                    }
                    barriers.push(BlueprintBarrier {
                        block_id: world.block_id,
                        layer: route.layer,
                        polygon: route.points.clone(),
                        bounds,
                        member_nets,
                        kind: route.kind,
                    });
                }
            }
            blocks.push(world);
        }
        Self { blocks, barriers }
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.barriers.is_empty()
    }
}

/// Committed exact blueprint copper protected from Stage 4 foreign-net rip-up
/// and destructive `polish.rs` smoothing.
#[derive(Clone, Debug, Default)]
pub struct ProtectedBlueprintCopper {
    pub tracks: BTreeSet<Id>,
    pub vias: BTreeSet<Id>,
    pub nets: BTreeSet<Id>,
}

/// Result of Pass 3a (`commit_exact_blueprints`).
#[derive(Clone, Debug, Default)]
pub struct ExactBlueprintCommit {
    /// `(block_id, route_index)` pairs committed verbatim (or already matching verbatim).
    pub exact_routes: BTreeSet<(Id, usize)>,
    /// `(block_id, route_index)` pairs blocked by an obstacle or shifted pad -> Pass 3b guide.
    pub fallback_routes: Vec<(Id, usize)>,
    /// Exact blueprint copper to protect from Stage 4 rip-up and Stage 6 smoothing.
    pub protected: ProtectedBlueprintCopper,
}

fn keepout_layers_match(layers: &KeepoutLayers, layer: CopperLayer) -> bool {
    match layers {
        KeepoutLayers::All => true,
        KeepoutLayers::Only(list) => list.contains(&layer),
    }
}

fn segment_hits_polygon(a: Point, b: Point, poly: &[Point], pb: Bounds, expand: f64) -> bool {
    let seg_b = Bounds::point(a).including(b).inflated(expand);
    if !seg_b.intersects(&pb) {
        return false;
    }
    if polygon_contains(poly, a) || polygon_contains(poly, b) {
        return true;
    }
    polyline_polygon_distance(&[a, b], poly) <= expand + 1e-6
}

fn point_hits_polygon(pt: Point, poly: &[Point], pb: Bounds, expand: f64) -> bool {
    if !pb.inflated(expand).contains(pt) {
        return false;
    }
    if polygon_contains(poly, pt) {
        return true;
    }
    for i in 0..poly.len() {
        if segment_distance(pt, poly[i], poly[(i + 1) % poly.len()]) <= expand + 1e-6 {
            return true;
        }
    }
    false
}

/// Check whether track segment `a -> b` on `layer` violates any board/footprint
/// keepout (`forbid.tracks`) or any foreign blueprint `Keepout`/`Pour` barrier.
fn segment_hits_keepouts(
    a: Point,
    b: Point,
    layer: CopperLayer,
    half_width: f64,
    net: Id,
    board_keepouts: &[(Bounds, Vec<Point>, KeepoutLayers)],
    barriers: &[BlueprintBarrier],
) -> bool {
    for (kb, kr, kl) in board_keepouts {
        if keepout_layers_match(kl, layer) && segment_hits_polygon(a, b, kr, *kb, half_width) {
            return true;
        }
    }
    for bar in barriers {
        if bar.layer == layer
            && !bar.member_nets.contains(&net)
            && segment_hits_polygon(a, b, &bar.polygon, bar.bounds, half_width)
        {
            return true;
        }
    }
    false
}

/// Check whether via at `pt` violates any board/footprint keepout (`forbid.vias`)
/// or any foreign blueprint `Keepout`/`Pour` barrier.
fn via_hits_keepouts(
    pt: Point,
    radius: f64,
    net: Id,
    via_keepouts: &[(Bounds, Vec<Point>)],
    barriers: &[BlueprintBarrier],
) -> bool {
    for (kb, kr) in via_keepouts {
        if point_hits_polygon(pt, kr, *kb, radius) {
            return true;
        }
    }
    for bar in barriers {
        if !bar.member_nets.contains(&net)
            && point_hits_polygon(pt, &bar.polygon, bar.bounds, radius)
        {
            return true;
        }
    }
    false
}

fn quantize_50um(p: Point) -> (i64, i64) {
    ((p[0] * 20.0).round() as i64, (p[1] * 20.0).round() as i64)
}

fn seg_key(layer: CopperLayer, a: Point, b: Point) -> (CopperLayer, (i64, i64), (i64, i64)) {
    let qa = quantize_50um(a);
    let qb = quantize_50um(b);
    if qa <= qb {
        (layer, qa, qb)
    } else {
        (layer, qb, qa)
    }
}

/// Stage 2c Pass 3a: commit DRC-clean internal blueprint tracks and vias
/// verbatim at the blueprint's exact width and layer, snapping endpoints
/// within `<= 0.5 mm` to matching live member pads.
pub fn commit_exact_blueprints(
    work: &mut Project,
    plan: &WorldBlueprintPlan,
    scope: Option<&BTreeSet<Id>>,
) -> ExactBlueprintCommit {
    let mut commit = ExactBlueprintCommit::default();
    if plan.is_empty() {
        return commit;
    }

    let mut drc = drc_defect_counts(work);

    // Precompute track and via keepouts on the board.
    let mut track_keepouts: Vec<(Bounds, Vec<Point>, KeepoutLayers)> = Vec::new();
    let mut via_keepouts: Vec<(Bounds, Vec<Point>)> = Vec::new();
    for k in &*work.keepouts {
        let ring = flatten(&k.outline, 0.05);
        if ring.len() >= 3
            && let Some(b) = Bounds::of(ring.iter().copied())
        {
            if k.forbid.tracks {
                track_keepouts.push((b, ring.clone(), k.layers.clone()));
            }
            if k.forbid.vias {
                via_keepouts.push((b, ring));
            }
        }
    }
    for pk in placed_keepouts(work) {
        let ring = flatten(&pk.keepout.outline, 0.05);
        if ring.len() >= 3
            && let Some(b) = Bounds::of(ring.iter().copied())
        {
            if pk.keepout.forbid.tracks {
                track_keepouts.push((b, ring.clone(), pk.keepout.layers.clone()));
            }
            if pk.keepout.forbid.vias {
                via_keepouts.push((b, ring));
            }
        }
    }

    // Index placed pads per `(instance, net)` for <= 0.5 mm endpoint snapping.
    let mut pads_by_inst_net: BTreeMap<(Id, Id), Vec<Point>> = BTreeMap::new();
    for pp in placed_pads(work) {
        if let Some(net_id) = pad_to_net_id(work, pp.instance, &pp.pad.number) {
            let center = pp.outline().bounds(0.0).center();
            pads_by_inst_net
                .entry((pp.instance, net_id))
                .or_default()
                .push(center);
        }
    }

    for block_bp in &plan.blocks {
        let Some(block_members) = work.block(block_bp.block_id).map(|b| b.members.clone()) else {
            continue;
        };

        // Collect all live pad centers belonging to `block_members`, indexed by net.
        let mut block_pads_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
        for &m in &block_members {
            for (&(inst, net), pts) in &pads_by_inst_net {
                if inst == m {
                    block_pads_by_net
                        .entry(net)
                        .or_default()
                        .extend_from_slice(pts);
                }
            }
        }

        type QuantPt = (i64, i64);
        type TrackSegKey = (Id, CopperLayer, QuantPt, QuantPt);

        // Pre-index existing vias and tracks by quantized position for O(log N) exact-match checks.
        let mut existing_vias: BTreeMap<(Id, QuantPt), Id> = work
            .vias
            .iter()
            .map(|v| ((v.net, quantize_50um(v.position_mm())), v.id))
            .collect();
        let mut existing_tracks: BTreeMap<TrackSegKey, Id> = work
            .tracks
            .iter()
            .map(|t| {
                let (l, qa, qb) = seg_key(t.layer, t.start_mm(), t.end_mm());
                ((t.net, l, qa, qb), t.id)
            })
            .collect();

        // 1. Commit DRC-clean blueprint vias.
        for via in &block_bp.vias {
            if scope.is_some_and(|s| !s.contains(&via.net)) {
                continue;
            }
            let vkey = (via.net, quantize_50um(via.position));
            if let Some(&existing_id) = existing_vias.get(&vkey) {
                commit.protected.vias.insert(existing_id);
                commit.protected.nets.insert(via.net);
                continue;
            }
            if via_hits_keepouts(
                via.position,
                via.diameter_mm * 0.5,
                via.net,
                &via_keepouts,
                &plan.barriers,
            ) {
                continue;
            }
            let mut trial = work.clone();
            let Ok(vid) = trial.allocate() else {
                continue;
            };
            let Ok(pos_nm) = crate::units::PointNm::from_mm_f64_rounded(via.position) else {
                continue;
            };
            let Ok(drill_nm) = crate::units::Nm::from_mm_f64_rounded(via.drill_mm) else {
                continue;
            };
            let Ok(diameter_nm) = crate::units::Nm::from_mm_f64_rounded(via.diameter_mm) else {
                continue;
            };
            trial.vias.push(Via {
                id: vid,
                net: via.net,
                position: pos_nm,
                drill_nm,
                diameter_nm,
                span: ViaSpan::Through,
                tenting: crate::model::ViaTenting::None,
                fill: ViaFill::None,
                backdrill: None,
                locked: false,
            });
            if !adds_drc_defect(&drc, &trial) {
                *work = trial;
                drc.sync_copper(work);
                existing_vias.insert(vkey, vid);
                commit.protected.vias.insert(vid);
                commit.protected.nets.insert(via.net);
            }
        }

        // 2. Commit DRC-clean blueprint tracks (Pass 3a); defer obstructed ones to Pass 3b.
        for (route_idx, route) in block_bp.routes.iter().enumerate() {
            if route.kind != BlueprintRouteKind::Track || route.points.len() < 2 {
                continue;
            }
            let Some(net) = route.net else {
                continue;
            };
            if scope.is_some_and(|s| !s.contains(&net)) {
                continue;
            }

            // Snap start & end points within <= 0.5 mm to the nearest matching-net
            // pad on a member of this block.
            let mut pts = route.points.clone();
            if let Some(net_pads) = block_pads_by_net.get(&net) {
                if let Some(first) = pts.first_mut()
                    && let Some(&nearest) = net_pads
                        .iter()
                        .min_by(|a, b| distance(**a, *first).total_cmp(&distance(**b, *first)))
                    && distance(nearest, *first) <= EXACT_SNAP_TOL_MM
                {
                    *first = nearest;
                }
                if let Some(last) = pts.last_mut()
                    && let Some(&nearest) = net_pads
                        .iter()
                        .min_by(|a, b| distance(**a, *last).total_cmp(&distance(**b, *last)))
                    && distance(nearest, *last) <= EXACT_SNAP_TOL_MM
                {
                    *last = nearest;
                }
            }

            // Check if every segment is already present verbatim on `work`.
            let mut already_present_ids = Vec::new();
            let mut all_present = true;
            let mut non_empty_segs = 0usize;
            for seg in pts.windows(2) {
                let (a, b) = (seg[0], seg[1]);
                if distance(a, b) < 1e-4 {
                    continue;
                }
                non_empty_segs += 1;
                let (l, qa, qb) = seg_key(route.layer, a, b);
                if let Some(&existing_id) = existing_tracks.get(&(net, l, qa, qb)) {
                    already_present_ids.push(existing_id);
                } else {
                    all_present = false;
                }
            }
            if non_empty_segs == 0 {
                commit.exact_routes.insert((block_bp.block_id, route_idx));
                continue;
            }
            if all_present {
                for tid in already_present_ids {
                    commit.protected.tracks.insert(tid);
                }
                commit.protected.nets.insert(net);
                commit.exact_routes.insert((block_bp.block_id, route_idx));
                continue;
            }

            // Check keepout / barrier clearance on every segment first.
            let half_w = route.width_mm.max(0.05) * 0.5;
            let hits_keepout = pts.windows(2).any(|seg| {
                distance(seg[0], seg[1]) >= 1e-4
                    && segment_hits_keepouts(
                        seg[0],
                        seg[1],
                        route.layer,
                        half_w,
                        net,
                        &track_keepouts,
                        &plan.barriers,
                    )
            });
            if hits_keepout {
                commit.fallback_routes.push((block_bp.block_id, route_idx));
                continue;
            }

            // Attempt atomic DRC-gated commit of the entire blueprint polyline.
            let mut trial = work.clone();
            let mut new_ids = Vec::new();
            let mut alloc_ok = true;
            for seg in pts.windows(2) {
                let (a, b) = (seg[0], seg[1]);
                if distance(a, b) < 1e-4 {
                    continue;
                }
                let Ok(tid) = trial.allocate() else {
                    alloc_ok = false;
                    break;
                };
                let (Ok(start_nm), Ok(end_nm), Ok(width_nm)) = (
                    crate::units::PointNm::from_mm_f64_rounded(a),
                    crate::units::PointNm::from_mm_f64_rounded(b),
                    crate::units::Nm::from_mm_f64_rounded(route.width_mm),
                ) else {
                    alloc_ok = false;
                    break;
                };
                trial.tracks.push(Track {
                    id: tid,
                    net,
                    start: start_nm,
                    end: end_nm,
                    width_nm,
                    layer: route.layer,
                    arc: None,
                    teardrop: None,
                    locked: false,
                });
                new_ids.push((tid, seg_key(route.layer, a, b)));
            }

            if alloc_ok && !new_ids.is_empty() && !adds_drc_defect(&drc, &trial) {
                *work = trial;
                drc.sync_copper(work);
                for (tid, (l, qa, qb)) in new_ids {
                    existing_tracks.insert((net, l, qa, qb), tid);
                    commit.protected.tracks.insert(tid);
                }
                commit.protected.nets.insert(net);
                commit.exact_routes.insert((block_bp.block_id, route_idx));
            } else {
                commit.fallback_routes.push((block_bp.block_id, route_idx));
            }
        }
    }

    commit
}

/// Stage 2c Pass 3b: build high-affinity [`BlueprintNetGuide`]s for every
/// blueprint track route that could not be committed verbatim in Pass 3a.
pub fn build_blueprint_guides(
    plan: &WorldBlueprintPlan,
    commit: &ExactBlueprintCommit,
) -> Vec<BlueprintNetGuide> {
    let mut guides = Vec::new();
    for block_bp in &plan.blocks {
        for (route_idx, route) in block_bp.routes.iter().enumerate() {
            if route.kind != BlueprintRouteKind::Track || route.points.len() < 2 {
                continue;
            }
            if commit
                .exact_routes
                .contains(&(block_bp.block_id, route_idx))
            {
                continue;
            }
            let Some(net) = route.net else {
                continue;
            };
            let Some(raw_bounds) = Bounds::of(route.points.iter().copied()) else {
                continue;
            };
            let corridor_half_width_mm = (route.width_mm * 1.5).max(0.45);
            guides.push(BlueprintNetGuide {
                block_id: block_bp.block_id,
                net,
                preferred_layer: route.layer,
                preferred_width_mm: route.width_mm,
                polyline: route.points.clone(),
                corridor_half_width_mm,
                region_bounds: raw_bounds.inflated(3.0),
            });
        }
    }
    guides
}

/// Measure the maximum distance (mm) from sampled points along `polyline` to
/// the closest committed track of `net` on `project` (`None` if `net` has no
/// committed tracks).
fn measure_polyline_deviation_mm(project: &Project, net: Id, polyline: &[Point]) -> Option<f64> {
    let net_tracks: Vec<&Track> = project.tracks.iter().filter(|t| t.net == net).collect();
    if net_tracks.is_empty() || polyline.len() < 2 {
        return None;
    }
    let mut max_dev = 0.0_f64;
    for seg in polyline.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        let len = distance(a, b);
        let steps = (len / 0.5).ceil().clamp(1.0, 20.0) as usize;
        for s in 0..=steps {
            let t = s as f64 / steps as f64;
            let sample = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
            let nearest = net_tracks
                .iter()
                .map(|tr| segment_distance(sample, tr.start_mm(), tr.end_mm()))
                .fold(f64::INFINITY, f64::min);
            if nearest.is_finite() {
                max_dev = max_dev.max(nearest);
            }
        }
    }
    Some(max_dev)
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Compute per-block blueprint adherence metrics on the final routed `project`.
pub fn compute_blueprint_adherence(
    project: &Project,
    plan: &WorldBlueprintPlan,
    commit: &ExactBlueprintCommit,
) -> Vec<BlockBlueprintAdherence> {
    let mut out = Vec::new();
    for block_bp in &plan.blocks {
        let mut routes_total = 0usize;
        let mut routes_exact = 0usize;
        let mut routes_guided = 0usize;
        let mut routes_deviated = 0usize;
        let mut max_deviation_mm = 0.0_f64;

        for (route_idx, route) in block_bp.routes.iter().enumerate() {
            if route.kind != BlueprintRouteKind::Track || route.points.len() < 2 {
                continue;
            }
            routes_total += 1;
            if commit
                .exact_routes
                .contains(&(block_bp.block_id, route_idx))
            {
                routes_exact += 1;
                continue;
            }
            if let Some(net) = route.net
                && let Some(dev) = measure_polyline_deviation_mm(project, net, &route.points)
            {
                max_deviation_mm = max_deviation_mm.max(dev);
                if dev <= GUIDED_MAX_DEV_MM {
                    routes_guided += 1;
                } else {
                    routes_deviated += 1;
                }
            } else {
                routes_deviated += 1;
            }
        }

        if routes_total > 0 {
            out.push(BlockBlueprintAdherence {
                block_id: block_bp.block_id,
                block_name: block_bp.block_name.clone(),
                routes_total,
                routes_exact,
                routes_guided,
                routes_deviated,
                max_deviation_mm: round4(max_deviation_mm),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::blocks::BlockCommand;
    use crate::layout::autoroute::{AutorouteBrief, RoutingProfile, plan_autoroute};
    use crate::layout::blocks::classify_block_nets;
    use crate::layout::{LayoutCommand, RouteRequest};
    use crate::model::Layer;
    use crate::units::PointNm;
    use crate::{Engine, Operation, Outcome};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    type InstancedBoard = (Engine, Id, Id, Id, Id);

    fn run(engine: &mut Engine, op: Operation) -> Fallible {
        let rev = engine.revision();
        let _ = engine.apply(rev, op)?;
        Ok(())
    }

    fn setup_instanced_blueprint_board() -> Fallible<InstancedBoard> {
        let mut engine = Engine::demo()?;
        // Clear any demo tracks/vias.
        let mut file = engine.to_file();
        file.project.tracks.clear();
        file.project.vias.clear();
        engine = Engine::from_file(file)?;

        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;
        run(
            &mut engine,
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![
                    crate::layout::arrange::PartMove {
                        instance: r1,
                        position: [12.0, 15.0],
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    },
                    crate::layout::arrange::PartMove {
                        instance: r2,
                        position: [20.0, 15.0],
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    },
                ],
                copper: None,
            }),
        )?;
        let rev = engine.revision();
        let src_block = match engine.apply(
            rev,
            Operation::Block(BlockCommand::Add {
                parts: vec![r1, r2],
                name: Some("Template".into()),
            }),
        )? {
            Outcome::BlockAdded { block } => block,
            other => return Err(format!("unexpected: {other:?}").into()),
        };

        // Instance the block on schematic.
        let sheet = engine.project().sheets.first();
        let rev = engine.revision();
        let inst_block = match engine.apply(
            rev,
            Operation::Block(BlockCommand::InstanceSchematic {
                source_block: src_block,
                sheet,
                offset_nm: PointNm::from_mm_f64_rounded([30.0, 0.0])?,
                name: Some("Instance2".into()),
            }),
        )? {
            Outcome::BlockAdded { block } => block,
            other => return Err(format!("unexpected: {other:?}").into()),
        };

        let src_blk = engine
            .project()
            .block(src_block)
            .ok_or("missing src block")?;
        let inst_blk = engine
            .project()
            .block(inst_block)
            .ok_or("missing inst block")?;
        let r1_slot = src_blk
            .slot_bindings
            .iter()
            .find_map(|(k, &v)| (v == r1).then(|| k.clone()))
            .ok_or("r1 slot")?;
        let r2_slot = src_blk
            .slot_bindings
            .iter()
            .find_map(|(k, &v)| (v == r2).then(|| k.clone()))
            .ok_or("r2 slot")?;
        let r1_copy = *inst_blk.slot_bindings.get(&r1_slot).ok_or("r1_copy")?;
        let r2_copy = *inst_blk.slot_bindings.get(&r2_slot).ok_or("r2_copy")?;

        // Place Instance 2 rotated 90° and flipped to Bottom.
        run(
            &mut engine,
            Operation::Layout(LayoutCommand::Place {
                instance: r1_copy,
                position: [36.0, 15.0],
                rotation_deg: 90.0,
                layer: Layer::Bottom,
            }),
        )?;
        run(
            &mut engine,
            Operation::Layout(LayoutCommand::Place {
                instance: r2_copy,
                position: [36.0, 23.0],
                rotation_deg: 90.0,
                layer: Layer::Bottom,
            }),
        )?;

        let p1 = classify_block_nets(
            engine.project(),
            engine.project().block(src_block).ok_or("b1")?,
        );
        let p2 = classify_block_nets(
            engine.project(),
            engine.project().block(inst_block).ok_or("b2")?,
        );
        let net1 = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                p1.internal_nets.contains(&n.id)
                    && n.terminals.iter().any(|e| e.instance == r1)
                    && n.terminals.iter().any(|e| e.instance == r2)
            })
            .map(|n| n.id)
            .ok_or("net1")?;
        let net2 = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                p2.internal_nets.contains(&n.id)
                    && n.terminals.iter().any(|e| e.instance == r1_copy)
                    && n.terminals.iter().any(|e| e.instance == r2_copy)
            })
            .map(|n| n.id)
            .ok_or("net2")?;

        // Pre-route Instance 1 with an explicit 0.45 mm zig-zag blueprint route so
        // we can verify verbatim commitment AND polish protection!
        let pa = placed_pads(engine.project())
            .into_iter()
            .find(|p| {
                p.instance == r1
                    && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(net1)
            })
            .ok_or("pa")?
            .outline()
            .bounds(0.0)
            .center();
        let pb = placed_pads(engine.project())
            .into_iter()
            .find(|p| {
                p.instance == r2
                    && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(net1)
            })
            .ok_or("pb")?
            .outline()
            .bounds(0.0)
            .center();
        let mid1 = [pa[0] + 1.5, pa[1] + 2.0];
        let mid2 = [pb[0] - 1.5, pb[1] + 2.0];
        for (a, b) in [(pa, mid1), (mid1, mid2), (mid2, pb)] {
            run(
                &mut engine,
                Operation::Layout(LayoutCommand::Route {
                    request: RouteRequest {
                        net: net1,
                        start: a,
                        end: b,
                        width: 0.45,
                        layer: CopperLayer::Top,
                    },
                }),
            )?;
        }

        // Capture blueprint on Template (without stamping Instance 2, so SparkRoute
        // must route BOTH Template and rotated/flipped Instance 2 from bare copper!).
        run(
            &mut engine,
            Operation::Block(BlockCommand::CaptureBlueprint {
                id: src_block,
                source: Some("ref".into()),
                sync_instances: false,
            }),
        )?;

        // Strip all copper so SparkRoute routes both blocks purely from the blueprint!
        let mut bare = engine.to_file();
        bare.project.tracks.clear();
        bare.project.vias.clear();
        engine = Engine::from_file(bare)?;

        Ok((engine, src_block, inst_block, net1, net2))
    }

    #[test]
    fn blueprint_pass_3a_commits_exact_copper_on_template_and_rotated_flipped_instance() -> Fallible
    {
        let (engine, src_block, inst_block, net1, net2) = setup_instanced_blueprint_board()?;
        let plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        assert_eq!(
            plan.report.open_connections, 0,
            "{:?}",
            plan.report.summary_lines
        );
        assert!(
            plan.report.findings_new.is_empty(),
            "unexpected DRC: {:?}",
            plan.report.findings_new
        );

        let diag = plan
            .report
            .diagnostics
            .as_ref()
            .ok_or("diagnostics missing")?;
        assert_eq!(
            diag.blueprint_adherence.len(),
            2,
            "{:?}",
            diag.blueprint_adherence
        );
        for adh in &diag.blueprint_adherence {
            assert_eq!(
                adh.routes_exact, adh.routes_total,
                "expected exact Pass 3a: {adh:?}"
            );
            assert_eq!(adh.routes_deviated, 0);
            assert!(
                adh.max_deviation_mm <= 1e-6,
                "expected 0.0 deviation for exact blueprint commit, got {adh:?}"
            );
        }
        assert!(
            diag.blueprint_adherence
                .iter()
                .any(|a| a.block_id == src_block)
        );
        assert!(
            diag.blueprint_adherence
                .iter()
                .any(|a| a.block_id == inst_block)
        );

        // Verify exact blueprint width (0.45 mm) and mirrored layer on Instance 2!
        let n1_tracks: Vec<_> = plan.edits.add.iter().filter(|t| t.net == net1).collect();
        let n2_tracks: Vec<_> = plan.edits.add.iter().filter(|t| t.net == net2).collect();
        assert_eq!(
            n1_tracks.len(),
            3,
            "template blueprint polyline must not be smoothed away"
        );
        assert_eq!(
            n2_tracks.len(),
            3,
            "instance blueprint polyline must not be smoothed away"
        );
        assert!(
            n1_tracks
                .iter()
                .all(|t| t.layer == CopperLayer::Top && (t.width - 0.45).abs() < 1e-4)
        );
        assert!(
            n2_tracks
                .iter()
                .all(|t| t.layer == CopperLayer::Bottom && (t.width - 0.45).abs() < 1e-4)
        );
        Ok(())
    }

    #[test]
    fn blueprint_pass_3b_guides_mimicry_around_obstacle_with_zero_drc() -> Fallible {
        let (engine, src_block, _inst_block, net1, net2) = setup_instanced_blueprint_board()?;

        // Place a compact locked foreign-net obstacle directly across Template's
        // blueprint polyline (y=17.0) so Pass 3a rejects exact commit and
        // Pass 3b guides SparkRoute cleanly around the obstacle while hugging
        // the reference geometry!
        let mut proj = engine.project().clone();
        let foreign_net = net2;
        let obs_id = proj.allocate()?;
        proj.tracks.push(Track {
            id: obs_id,
            net: foreign_net,
            start: PointNm::from_mm_f64_rounded([16.0, 16.6])?,
            end: PointNm::from_mm_f64_rounded([16.0, 17.6])?,
            width_nm: crate::units::Nm::from_mm_f64_rounded(0.4)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: true,
        });

        let plan = plan_autoroute(
            &proj,
            &AutorouteBrief {
                nets: vec![net1],
                ..Default::default()
            },
            &RoutingProfile::default(),
        )?;
        let n1_row = plan
            .report
            .nets
            .iter()
            .find(|r| r.net == net1)
            .ok_or("net1 row missing")?;
        assert_eq!(
            n1_row.open_connections, 0,
            "expected net1 routed via Pass 3b mimicry: {:?}",
            plan.report.summary_lines
        );
        assert!(
            plan.report.findings_new.is_empty(),
            "Pass 3b guided route must have 0 DRC: {:?}",
            plan.report.findings_new
        );
        let diag = plan
            .report
            .diagnostics
            .as_ref()
            .ok_or("diagnostics missing")?;
        let adh = diag
            .blueprint_adherence
            .iter()
            .find(|a| a.block_id == src_block)
            .ok_or("template adherence missing")?;
        assert_eq!(
            adh.routes_exact, 0,
            "obstacle should force Pass 3b fallback: {adh:?}"
        );
        assert!(
            adh.routes_guided >= 1,
            "expected Pass 3b guided mimicry: {adh:?}"
        );
        // Verify Pass 3b honored the blueprint's 0.45 mm preferred width!
        assert!(
            plan.edits
                .add
                .iter()
                .filter(|t| t.net == net1)
                .any(|t| (t.width - 0.45).abs() < 1e-4),
            "expected Pass 3b to inherit blueprint width 0.45 mm: {:?}",
            plan.edits.add
        );
        Ok(())
    }

    #[test]
    fn blueprint_keepout_blocks_foreign_nets_and_protects_blueprint_copper() -> Fallible {
        use crate::model::block::BlueprintRoute;

        let (mut engine, src_block, _inst_block, net1, net2) = setup_instanced_blueprint_board()?;
        // Attach a local Keepout polygon on Top inside Template block right along
        // a path a foreign net might try to cross.
        let mut bp = engine
            .project()
            .block(src_block)
            .and_then(|b| b.blueprint.clone())
            .ok_or("bp missing")?;
        bp.routes.push(BlueprintRoute {
            net_anchor: None,
            layer: CopperLayer::Top,
            width_nm: crate::units::Nm::ZERO,
            points: vec![
                PointNm::from_mm_f64_rounded([2.0, -4.0])?,
                PointNm::from_mm_f64_rounded([6.0, -4.0])?,
                PointNm::from_mm_f64_rounded([6.0, -1.0])?,
                PointNm::from_mm_f64_rounded([2.0, -1.0])?,
            ],
            kind: BlueprintRouteKind::Keepout,
        });
        run(
            &mut engine,
            Operation::Block(BlockCommand::SetBlueprint {
                id: src_block,
                blueprint: Some(bp),
            }),
        )?;

        let bp_plan = WorldBlueprintPlan::from_project(engine.project());
        assert_eq!(
            bp_plan.barriers.len(),
            2,
            "expected keepout resolved for BOTH Template (Top) and flipped Instance2 (Bottom)"
        );
        assert!(
            bp_plan
                .barriers
                .iter()
                .any(|b| b.block_id == src_block && b.layer == CopperLayer::Top)
        );
        assert!(
            bp_plan
                .barriers
                .iter()
                .any(|b| b.block_id == _inst_block && b.layer == CopperLayer::Bottom)
        );
        let space = crate::layout::route_space::RouteSpace::of(engine.project());
        let mut guidance = super::super::floorplan::FloorplanGuidance::default();
        guidance.merge_blueprint(&space, &[], &bp_plan.barriers);
        // World keepout is shifted by Template anchor (12, 15) -> [14..18, 11..14] on Top.
        assert!(
            guidance.point_in_protected_corridor(net2, CopperLayer::Top, [16.0, 12.5]),
            "foreign net must be blocked by blueprint Keepout"
        );
        assert!(
            guidance.segment_violates_forbid_corridor(
                net2,
                CopperLayer::Top,
                [13.0, 12.5],
                [19.0, 12.5],
            ),
            "foreign segment crossing blueprint Keepout must be rejected"
        );
        // Bottom layer unaffected by Top-only keepout.
        assert!(!guidance.point_in_protected_corridor(net2, CopperLayer::Bottom, [16.0, 12.5]));
        // Exact blueprint route on net1 still commits cleanly.
        let plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        assert_eq!(plan.report.open_connections, 0);
        assert!(
            plan.edits
                .add
                .iter()
                .any(|t| t.net == net1 && (t.width - 0.45).abs() < 1e-4)
        );
        Ok(())
    }
}
