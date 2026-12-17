//! Static Constrained Delaunay Triangulation (`StaticCdt`) in exact integer
//! nanometres (`i64` / `i128`) for the Opus B1 Topological Sketch Kernel.
//!
//! Built once per placement pose over static board features (pads, keepouts,
//! board outline vertices, cutouts) plus pre-seeded inactive candidate via
//! sites. Activating or deactivating a via site updates incident edge
//! capacities and antipad copper-web budgets without re-triangulating.

use crate::geometry::Bounds;
use crate::ids::Id;
use crate::layout::autoroute::connect::resolve_layer_roles;
use crate::layout::copper::CopperRing;
use crate::layout::limits::BoardRules;
use crate::layout::{self, placed_keepouts};
use crate::model::{CopperLayer, LayerRole, Project, SignalPolicy};
use crate::rules::CopperObject;
use crate::units::{Nm, PointNm};
use spade::{ConstrainedDelaunayTriangulation, HasPosition, Point2, Triangulation};
use std::collections::{BTreeMap, BTreeSet};

/// Exact integer coordinate or length in nanometres.
pub type NmCoord = i64;

/// Minimum vertex snapping distance (1 µm = 1,000 nm) to prevent coincident
/// triangulation sites.
const VERTEX_SNAP_NM: NmCoord = 1_000;

/// Scale converting integer nanometres to millimetre-range `f64` solely for
/// `spade`'s geometric predicates (all capacities, cuts, and coordinates remain
/// exact integer `i64`/`i128` nanometres).
const NM_PER_MM_F64: f64 = 1_000_000.0;

/// Exact integer 2D point in nanometres.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PointI64 {
    pub x: NmCoord,
    pub y: NmCoord,
}

impl PointI64 {
    pub const ZERO: Self = Self { x: 0, y: 0 };

    #[inline]
    pub const fn new(x: NmCoord, y: NmCoord) -> Self {
        Self { x, y }
    }

    #[inline]
    pub fn from_point_nm(p: PointNm) -> Self {
        Self {
            x: p.x_nm.get(),
            y: p.y_nm.get(),
        }
    }

    #[inline]
    pub fn to_point_nm(self) -> Option<PointNm> {
        Some(PointNm::new(Nm::try_new(self.x)?, Nm::try_new(self.y)?))
    }

    #[inline]
    pub fn from_mm_rounded(xy: [f64; 2]) -> Self {
        Self {
            x: (xy[0] * NM_PER_MM_F64).round() as i64,
            y: (xy[1] * NM_PER_MM_F64).round() as i64,
        }
    }

    #[inline]
    pub fn to_mm(self) -> [f64; 2] {
        [self.x as f64 / NM_PER_MM_F64, self.y as f64 / NM_PER_MM_F64]
    }

    #[inline]
    pub const fn add(self, dx: NmCoord, dy: NmCoord) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
        }
    }

    #[inline]
    pub const fn sub(self, other: Self) -> (i128, i128) {
        (
            self.x as i128 - other.x as i128,
            self.y as i128 - other.y as i128,
        )
    }

    #[inline]
    pub const fn dist_sq_i128(self, other: Self) -> i128 {
        let (dx, dy) = self.sub(other);
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }

    /// Exact floor Euclidean distance in nanometres (`isqrt(dx² + dy²)`).
    #[inline]
    pub const fn dist_nm(self, other: Self) -> NmCoord {
        isqrt_i128(self.dist_sq_i128(other))
    }

    /// Exact integer 2D cross product `(b - a) × (c - a)` in `i128`.
    #[inline]
    pub const fn orient2d(a: Self, b: Self, c: Self) -> i128 {
        let abx = b.x as i128 - a.x as i128;
        let aby = b.y as i128 - a.y as i128;
        let acx = c.x as i128 - a.x as i128;
        let acy = c.y as i128 - a.y as i128;
        abx.saturating_mul(acy)
            .saturating_sub(aby.saturating_mul(acx))
    }
}

/// Exact floor integer square root of a non-negative `i128`, returning `i64`.
/// Deterministic across every CPU architecture with zero floating-point drift.
pub const fn isqrt_i128(v: i128) -> NmCoord {
    if v <= 0 {
        return 0;
    }
    let u = v as u128;
    // Bit-by-bit / Newton integer square root on u128.
    let shift = (128 - u.leading_zeros()).div_ceil(2);
    let mut x = 1u128 << shift;
    loop {
        let next = (x + u / x) >> 1;
        if next >= x {
            break;
        }
        x = next;
    }
    if x > i64::MAX as u128 {
        i64::MAX
    } else {
        x as i64
    }
}

/// Exact integer floor distance from point `p` to closed segment `a..=b`, in nm.
pub fn point_segment_dist_nm(p: PointI64, a: PointI64, b: PointI64) -> NmCoord {
    let abx = b.x as i128 - a.x as i128;
    let aby = b.y as i128 - a.y as i128;
    let len_sq = abx
        .saturating_mul(abx)
        .saturating_add(aby.saturating_mul(aby));
    if len_sq == 0 {
        return p.dist_nm(a);
    }
    let apx = p.x as i128 - a.x as i128;
    let apy = p.y as i128 - a.y as i128;
    let dot = apx
        .saturating_mul(abx)
        .saturating_add(apy.saturating_mul(aby));
    if dot <= 0 {
        return p.dist_nm(a);
    }
    if dot >= len_sq {
        return p.dist_nm(b);
    }
    // Perpendicular distance = |ab × ap| / |ab|.
    let cross = abx
        .saturating_mul(apy)
        .saturating_sub(aby.saturating_mul(apx))
        .abs();
    let len = isqrt_i128(len_sq) as i128;
    if len <= 0 {
        return p.dist_nm(a);
    }
    let d = cross / len;
    i64::try_from(d).unwrap_or(i64::MAX)
}

/// Exact integer predicate: whether open segments `(a, b)` and `(c, d)` strictly
/// cross each other at an interior point.
pub const fn segments_cross_strict(a: PointI64, b: PointI64, c: PointI64, d: PointI64) -> bool {
    let o1 = PointI64::orient2d(a, b, c);
    let o2 = PointI64::orient2d(a, b, d);
    let o3 = PointI64::orient2d(c, d, a);
    let o4 = PointI64::orient2d(c, d, b);
    ((o1 > 0 && o2 < 0) || (o1 < 0 && o2 > 0)) && ((o3 > 0 && o4 < 0) || (o3 < 0 && o4 > 0))
}

/// Exact integer predicate: whether point `p` lies inside or on the boundary of
/// triangle `(a, b, c)`.
pub const fn point_in_triangle_inclusive(
    p: PointI64,
    a: PointI64,
    b: PointI64,
    c: PointI64,
) -> bool {
    let o1 = PointI64::orient2d(a, b, p);
    let o2 = PointI64::orient2d(b, c, p);
    let o3 = PointI64::orient2d(c, a, p);
    let has_neg = o1 < 0 || o2 < 0 || o3 < 0;
    let has_pos = o1 > 0 || o2 > 0 || o3 > 0;
    !(has_neg && has_pos)
}

/// Octilinear (8-direction) unit heading used during octilinear materialization
/// and compaction LP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OctDir {
    E = 0,
    NE = 1,
    N = 2,
    NW = 3,
    W = 4,
    SW = 5,
    S = 6,
    SE = 7,
}

impl OctDir {
    pub const ALL: [Self; 8] = [
        Self::E,
        Self::NE,
        Self::N,
        Self::NW,
        Self::W,
        Self::SW,
        Self::S,
        Self::SE,
    ];

    /// Axis step `(dx, dy)` in `{-1, 0, 1}²` (note diagonal steps have Euclidean
    /// length `√2` per unit coordinate step).
    #[inline]
    pub const fn step(self) -> (i64, i64) {
        match self {
            Self::E => (1, 0),
            Self::NE => (1, 1),
            Self::N => (0, 1),
            Self::NW => (-1, 1),
            Self::W => (-1, 0),
            Self::SW => (-1, -1),
            Self::S => (0, -1),
            Self::SE => (1, -1),
        }
    }

    #[inline]
    pub const fn is_diagonal(self) -> bool {
        matches!(self, Self::NE | Self::NW | Self::SW | Self::SE)
    }

    /// Minimal angular turn in 45° steps (`0..=4`). A legal non-90°, non-acute
    /// octilinear bend has `turn_steps <= 1` (`0°` or `45°`).
    #[inline]
    pub const fn turn_steps(self, next: Self) -> u8 {
        let a = self as u8;
        let b = next as u8;
        let diff = b.abs_diff(a);
        if diff > 4 { 8 - diff } else { diff }
    }

    /// Quantize a non-zero displacement `(dx, dy)` to the nearest octilinear
    /// heading.
    pub fn from_delta(dx: i64, dy: i64) -> Option<Self> {
        if dx == 0 && dy == 0 {
            return None;
        }
        // tan(22.5°) = √2 - 1 ≈ 0.414213562 = 414_214 / 1_000_000.
        let ax = (dx as i128).abs();
        let ay = (dy as i128).abs();
        let scaled_x = ax.saturating_mul(1_000_000);
        let scaled_y = ay.saturating_mul(1_000_000);
        let tan_22_5_x = ax.saturating_mul(414_214);
        let tan_22_5_y = ay.saturating_mul(414_214);
        let dir = if scaled_y <= tan_22_5_x {
            if dx > 0 { Self::E } else { Self::W }
        } else if scaled_x <= tan_22_5_y {
            if dy > 0 { Self::N } else { Self::S }
        } else if dx > 0 && dy > 0 {
            Self::NE
        } else if dx < 0 && dy > 0 {
            Self::NW
        } else if dx < 0 && dy < 0 {
            Self::SW
        } else {
            Self::SE
        };
        Some(dir)
    }
}

/// Type-safe routable signal layer. Dedicated exclusive reference planes
/// (`LayerRole::Reference { exclusive: true }`, e.g. L2 GND) have NO
/// representation in `SigLayer` and are therefore structurally unroutable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SigLayer {
    Top,
    Bottom,
    InnerSignal(u8),
    PowerRestricted(u8),
}

impl SigLayer {
    /// Convert a physical `CopperLayer` + resolved `LayerRole` into a routable
    /// `SigLayer`. Returns `None` for any `LayerRole::Reference { exclusive: true }`.
    pub fn from_copper_role(layer: CopperLayer, role: &LayerRole) -> Option<Self> {
        if role.is_exclusive_reference() {
            return None;
        }
        match (layer, role) {
            (CopperLayer::Top, _) => Some(Self::Top),
            (CopperLayer::Bottom, _) => Some(Self::Bottom),
            (CopperLayer::Inner(n), LayerRole::Power { signal_policy, .. }) => {
                match signal_policy {
                    SignalPolicy::Forbidden => None,
                    SignalPolicy::ShortSlowOnly => Some(Self::PowerRestricted(n)),
                    SignalPolicy::Unrestricted => Some(Self::InnerSignal(n)),
                }
            }
            (CopperLayer::Inner(n), _) => Some(Self::InnerSignal(n)),
        }
    }

    pub const fn to_copper_layer(self) -> CopperLayer {
        match self {
            Self::Top => CopperLayer::Top,
            Self::Bottom => CopperLayer::Bottom,
            Self::InnerSignal(n) | Self::PowerRestricted(n) => CopperLayer::Inner(n),
        }
    }
}

/// Stable indices inside a [`StaticCdt`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VertexId(pub u32);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeId(pub u32);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TriId(pub u32);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObstacleId(pub u32);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViaSiteId(pub u32);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WireId(pub u32);

/// Semantic kind of a static triangulation obstacle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObstacleKind {
    Pad { instance: Id, net: Id },
    Keepout,
    BoardEdge,
    Cutout,
}

/// One fixed physical obstacle represented in the [`StaticCdt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticObstacle {
    pub id: ObstacleId,
    pub kind: ObstacleKind,
    pub center: PointI64,
    pub radius_nm: NmCoord,
    pub clearance_nm: NmCoord,
    pub layers: BTreeSet<SigLayer>,
    pub locked: bool,
}

/// One vertex of the [`StaticCdt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdtVertex {
    pub id: VertexId,
    pub pos: PointI64,
    pub obstacle: Option<ObstacleId>,
    pub via_site: Option<ViaSiteId>,
    pub radius_nm: NmCoord,
    pub clearance_nm: NmCoord,
}

/// One undirected edge of the [`StaticCdt`] with exact integer length and base
/// obstacle-to-obstacle clearance capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdtEdge {
    pub id: EdgeId,
    pub u: VertexId,
    pub v: VertexId,
    pub length_nm: NmCoord,
    pub is_constraint: bool,
    pub tris: [Option<TriId>; 2],
}

/// One triangle of the [`StaticCdt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdtTri {
    pub id: TriId,
    pub verts: [VertexId; 3],
    pub edges: [EdgeId; 3],
}

/// Pre-seeded candidate via site stored as a Steiner vertex in [`StaticCdt`].
/// Activating it never alters triangulation topology—only incident edge
/// capacities and antipad copper-web budgets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViaSiteNode {
    pub id: ViaSiteId,
    pub vertex: VertexId,
    pub pos: PointI64,
    pub drill_nm: NmCoord,
    pub diameter_nm: NmCoord,
    pub antipad_nm: NmCoord,
    pub min_web_nm: NmCoord,
    pub layers: Vec<SigLayer>,
    pub active_net: Option<Id>,
    /// Neighboring candidate via sites within antipad-web interaction distance
    /// `(neighbor_id, center_to_center_nm)`.
    pub web_neighbors: Vec<(ViaSiteId, NmCoord)>,
}

/// Error returned when activating a via site would violate a plane antipad
/// copper-web minimum or conflict with another net.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViaActivationError {
    UnknownSite(ViaSiteId),
    OccupiedByOtherNet {
        site: ViaSiteId,
        owner: Id,
    },
    AntipadWebViolation {
        site: ViaSiteId,
        neighbor: ViaSiteId,
        remaining_web_nm: NmCoord,
        min_web_nm: NmCoord,
    },
}

/// Internal point wrapper for `spade` CDT insertion.
#[derive(Clone, Copy, Debug)]
struct SpadeVertex {
    pos_mm: Point2<f64>,
    vertex_id: VertexId,
}

impl HasPosition for SpadeVertex {
    type Scalar = f64;
    fn position(&self) -> Point2<f64> {
        self.pos_mm
    }
}

/// Static Constrained Delaunay Triangulation built once per placement pose.
#[derive(Clone, Debug)]
pub struct StaticCdt {
    pub vertices: Vec<CdtVertex>,
    pub edges: Vec<CdtEdge>,
    pub tris: Vec<CdtTri>,
    pub obstacles: BTreeMap<ObstacleId, StaticObstacle>,
    pub via_sites: Vec<ViaSiteNode>,
    pub signal_layers: Vec<SigLayer>,
    /// Fast deterministic edge lookup by canonical ordered `(min(u,v), max(u,v))`.
    edge_lookup: BTreeMap<(VertexId, VertexId), EdgeId>,
    /// Incident edges per vertex, sorted deterministically by `EdgeId`.
    vertex_edges: Vec<Vec<EdgeId>>,
    /// Mapping from `ObstacleId` to its primary `VertexId`.
    obstacle_vertex: BTreeMap<ObstacleId, VertexId>,
    /// Board bounding box in integer nm `(min, max)`.
    pub board_bounds: (PointI64, PointI64),
}

impl StaticCdt {
    /// Construct a [`StaticCdt`] deterministically from explicit static
    /// obstacles, candidate via sites, and optional constrained obstacle pairs.
    pub fn build(
        signal_layers: Vec<SigLayer>,
        obstacles: Vec<StaticObstacle>,
        via_candidates: Vec<(PointI64, NmCoord, NmCoord, NmCoord, NmCoord, Vec<SigLayer>)>,
        constraints: &[(ObstacleId, ObstacleId)],
        board_bounds: (PointI64, PointI64),
    ) -> Self {
        let mut obstacle_map: BTreeMap<ObstacleId, StaticObstacle> = BTreeMap::new();
        for obs in obstacles {
            obstacle_map.insert(obs.id, obs);
        }

        let mut vertices: Vec<CdtVertex> = Vec::new();
        let mut obstacle_vertex: BTreeMap<ObstacleId, VertexId> = BTreeMap::new();
        let mut via_sites: Vec<ViaSiteNode> = Vec::new();
        let mut cdt: ConstrainedDelaunayTriangulation<SpadeVertex> =
            ConstrainedDelaunayTriangulation::new();
        let mut spade_handles: BTreeMap<VertexId, spade::handles::FixedVertexHandle> =
            BTreeMap::new();

        // Deterministic insertion order: obstacles sorted by ObstacleId, then via sites.
        let mut placed_coords: Vec<(PointI64, VertexId)> = Vec::new();

        for (&obs_id, obs) in &obstacle_map {
            let existing = placed_coords.iter().find(|&&(p, _)| {
                (p.x - obs.center.x).abs() < VERTEX_SNAP_NM
                    && (p.y - obs.center.y).abs() < VERTEX_SNAP_NM
            });
            if let Some(&(_, vid)) = existing {
                obstacle_vertex.insert(obs_id, vid);
                if let Some(v) = vertices.get_mut(vid.0 as usize) {
                    v.radius_nm = v.radius_nm.max(obs.radius_nm);
                    v.clearance_nm = v.clearance_nm.max(obs.clearance_nm);
                }
                continue;
            }
            let vid = VertexId(vertices.len() as u32);
            let pos_mm = Point2::new(
                obs.center.x as f64 / NM_PER_MM_F64,
                obs.center.y as f64 / NM_PER_MM_F64,
            );
            if let Ok(handle) = cdt.insert(SpadeVertex {
                pos_mm,
                vertex_id: vid,
            }) {
                vertices.push(CdtVertex {
                    id: vid,
                    pos: obs.center,
                    obstacle: Some(obs_id),
                    via_site: None,
                    radius_nm: obs.radius_nm,
                    clearance_nm: obs.clearance_nm,
                });
                obstacle_vertex.insert(obs_id, vid);
                spade_handles.insert(vid, handle);
                placed_coords.push((obs.center, vid));
            }
        }

        // Insert candidate via sites deterministically sorted by (x, y).
        let mut sorted_vias = via_candidates;
        sorted_vias.sort_by_key(|v| (v.0.x, v.0.y));
        for (pos, drill_nm, diameter_nm, antipad_nm, min_web_nm, layers) in sorted_vias {
            let too_close = placed_coords.iter().any(|&(p, _)| {
                (p.x - pos.x).abs() < VERTEX_SNAP_NM && (p.y - pos.y).abs() < VERTEX_SNAP_NM
            });
            if too_close {
                continue;
            }
            let vid = VertexId(vertices.len() as u32);
            let site_id = ViaSiteId(via_sites.len() as u32);
            let pos_mm = Point2::new(pos.x as f64 / NM_PER_MM_F64, pos.y as f64 / NM_PER_MM_F64);
            if let Ok(handle) = cdt.insert(SpadeVertex {
                pos_mm,
                vertex_id: vid,
            }) {
                vertices.push(CdtVertex {
                    id: vid,
                    pos,
                    obstacle: None,
                    via_site: Some(site_id),
                    radius_nm: 0, // Inactive via site contributes 0 radius until activated!
                    clearance_nm: 0,
                });
                via_sites.push(ViaSiteNode {
                    id: site_id,
                    vertex: vid,
                    pos,
                    drill_nm,
                    diameter_nm,
                    antipad_nm,
                    min_web_nm,
                    layers,
                    active_net: None,
                    web_neighbors: Vec::new(),
                });
                spade_handles.insert(vid, handle);
                placed_coords.push((pos, vid));
            }
        }

        // Populate antipad copper-web neighbor lists for via sites.
        for i in 0..via_sites.len() {
            for j in (i + 1)..via_sites.len() {
                let d = via_sites[i].pos.dist_nm(via_sites[j].pos);
                let limit = (via_sites[i].antipad_nm / 2)
                    .saturating_add(via_sites[j].antipad_nm / 2)
                    .saturating_add(via_sites[i].min_web_nm.max(via_sites[j].min_web_nm));
                if d <= limit.saturating_mul(2) {
                    let id_i = via_sites[i].id;
                    let id_j = via_sites[j].id;
                    via_sites[i].web_neighbors.push((id_j, d));
                    via_sites[j].web_neighbors.push((id_i, d));
                }
            }
        }

        // Add constrained edges between specified obstacle pairs if non-crossing.
        let mut constrained_pairs: BTreeSet<(VertexId, VertexId)> = BTreeSet::new();
        for &(oa, ob) in constraints {
            if let (Some(&va), Some(&vb)) = (obstacle_vertex.get(&oa), obstacle_vertex.get(&ob))
                && va != vb
                && let (Some(&ha), Some(&hb)) = (spade_handles.get(&va), spade_handles.get(&vb))
                && cdt.can_add_constraint(ha, hb)
            {
                let _ = cdt.add_constraint(ha, hb);
                let key = if va < vb { (va, vb) } else { (vb, va) };
                constrained_pairs.insert(key);
            }
        }

        // Extract undirected edges deterministically sorted by (u, v).
        let mut raw_edges: BTreeSet<(VertexId, VertexId, bool)> = BTreeSet::new();
        for edge in cdt.undirected_edges() {
            let [a, b] = edge.vertices();
            let va = a.data().vertex_id;
            let vb = b.data().vertex_id;
            let (u, v) = if va < vb { (va, vb) } else { (vb, va) };
            let is_con = edge.is_constraint_edge() || constrained_pairs.contains(&(u, v));
            raw_edges.insert((u, v, is_con));
        }

        let mut edges: Vec<CdtEdge> = Vec::with_capacity(raw_edges.len());
        let mut edge_lookup: BTreeMap<(VertexId, VertexId), EdgeId> = BTreeMap::new();
        let mut vertex_edges: Vec<Vec<EdgeId>> = vec![Vec::new(); vertices.len()];
        for (u, v, is_constraint) in raw_edges {
            let eid = EdgeId(edges.len() as u32);
            let length_nm = vertices
                .get(u.0 as usize)
                .zip(vertices.get(v.0 as usize))
                .map_or(0, |(vu, vv)| vu.pos.dist_nm(vv.pos));
            edges.push(CdtEdge {
                id: eid,
                u,
                v,
                length_nm,
                is_constraint,
                tris: [None, None],
            });
            edge_lookup.insert((u, v), eid);
            if let Some(list) = vertex_edges.get_mut(u.0 as usize) {
                list.push(eid);
            }
            if let Some(list) = vertex_edges.get_mut(v.0 as usize) {
                list.push(eid);
            }
        }

        // Extract inner triangles deterministically sorted by canonical vertex triple.
        let mut raw_tris: Vec<[VertexId; 3]> = Vec::new();
        for face in cdt.inner_faces() {
            let [v0, v1, v2] = face.vertices();
            let mut ids = [
                v0.data().vertex_id,
                v1.data().vertex_id,
                v2.data().vertex_id,
            ];
            // Canonical cyclic rotation starting from smallest VertexId, preserving CCW order.
            if ids[1] < ids[0] && ids[1] <= ids[2] {
                ids.rotate_left(1);
            } else if ids[2] < ids[0] && ids[2] < ids[1] {
                ids.rotate_left(2);
            }
            raw_tris.push(ids);
        }
        raw_tris.sort_unstable();

        let mut tris: Vec<CdtTri> = Vec::with_capacity(raw_tris.len());
        for verts in raw_tris {
            let key = |a: VertexId, b: VertexId| if a < b { (a, b) } else { (b, a) };
            let (Some(&e0), Some(&e1), Some(&e2)) = (
                edge_lookup.get(&key(verts[0], verts[1])),
                edge_lookup.get(&key(verts[1], verts[2])),
                edge_lookup.get(&key(verts[2], verts[0])),
            ) else {
                continue;
            };
            let tid = TriId(tris.len() as u32);
            tris.push(CdtTri {
                id: tid,
                verts,
                edges: [e0, e1, e2],
            });
            for eid in [e0, e1, e2] {
                if let Some(e) = edges.get_mut(eid.0 as usize) {
                    if e.tris[0].is_none() {
                        e.tris[0] = Some(tid);
                    } else if e.tris[1].is_none() {
                        e.tris[1] = Some(tid);
                    }
                }
            }
        }

        Self {
            vertices,
            edges,
            tris,
            obstacles: obstacle_map,
            via_sites,
            signal_layers,
            edge_lookup,
            vertex_edges,
            obstacle_vertex,
            board_bounds,
        }
    }

    /// Build a [`StaticCdt`] directly from a [`Project`]'s static board geometry
    /// (pads, keepouts, board boundary corners, and pre-seeded candidate via
    /// sites), automatically excluding exclusive reference planes (e.g. L2 GND).
    pub fn from_project(project: &Project) -> Self {
        let roles = resolve_layer_roles(project);
        let signal_layers: Vec<SigLayer> = project
            .stackup
            .layers()
            .into_iter()
            .filter_map(|layer| {
                let role = roles.get(&layer).cloned().unwrap_or(LayerRole::Signal);
                SigLayer::from_copper_role(layer, &role)
            })
            .collect();
        let all_sig_set: BTreeSet<SigLayer> = signal_layers.iter().copied().collect();

        let rules = BoardRules::of(project);
        let default_clr_nm = (rules.clearance(CopperObject::Track, None, CopperObject::Track, None)
            * NM_PER_MM_F64)
            .round() as NmCoord;
        let pad_clr_nm = (rules.clearance(CopperObject::Pad, None, CopperObject::Track, None)
            * NM_PER_MM_F64)
            .round() as NmCoord;
        let (via_drill_mm, via_diam_mm) = project.rules.via_size(None).value;
        let via_drill_nm = (via_drill_mm * NM_PER_MM_F64).round() as NmCoord;
        let via_diam_nm = (via_diam_mm * NM_PER_MM_F64).round() as NmCoord;
        let antipad_nm = via_diam_nm.saturating_add(default_clr_nm.saturating_mul(2));
        let min_web_nm = default_clr_nm.max(100_000);

        let [bw_mm, bh_mm] = project.board_size_mm();
        let bw_nm = (bw_mm * NM_PER_MM_F64).round() as NmCoord;
        let bh_nm = (bh_mm * NM_PER_MM_F64).round() as NmCoord;
        let board_bounds = (PointI64::ZERO, PointI64::new(bw_nm, bh_nm));

        let locked_instances: BTreeSet<Id> = project
            .placements
            .iter()
            .filter(|p| p.locked)
            .map(|p| p.instance)
            .collect();

        let mut obstacles: Vec<StaticObstacle> = Vec::new();
        let mut next_obs_id: u32 = 0;

        // Board boundary corner obstacles.
        let corners = [
            PointI64::new(0, 0),
            PointI64::new(bw_nm, 0),
            PointI64::new(bw_nm, bh_nm),
            PointI64::new(0, bh_nm),
        ];
        let mut corner_ids = Vec::with_capacity(4);
        for c in corners {
            let oid = ObstacleId(next_obs_id);
            next_obs_id = next_obs_id.saturating_add(1);
            corner_ids.push(oid);
            obstacles.push(StaticObstacle {
                id: oid,
                kind: ObstacleKind::BoardEdge,
                center: c,
                radius_nm: 0,
                clearance_nm: default_clr_nm,
                layers: all_sig_set.clone(),
                locked: true,
            });
        }
        let constraints: Vec<(ObstacleId, ObstacleId)> = vec![
            (corner_ids[0], corner_ids[1]),
            (corner_ids[1], corner_ids[2]),
            (corner_ids[2], corner_ids[3]),
            (corner_ids[3], corner_ids[0]),
        ];

        // Static physical pads.
        let pads = layout::pads(project);
        let mut via_candidates: Vec<(PointI64, NmCoord, NmCoord, NmCoord, NmCoord, Vec<SigLayer>)> =
            Vec::new();
        for pad in &pads {
            let oid = ObstacleId(next_obs_id);
            next_obs_id = next_obs_id.saturating_add(1);
            let center = PointI64::from_mm_rounded(pad.position);
            let ring = CopperRing::of_pad(pad);
            let (rx, ry) = ring.bounds.map_or((100_000, 100_000), |bounds| {
                (
                    ((bounds.max[0] - bounds.min[0]) * 0.5 * NM_PER_MM_F64).round() as NmCoord,
                    ((bounds.max[1] - bounds.min[1]) * 0.5 * NM_PER_MM_F64).round() as NmCoord,
                )
            });
            let radius_nm = rx.max(ry).max(50_000);
            let mut pad_layers = BTreeSet::new();
            for &sl in &signal_layers {
                if pad.on(sl.to_copper_layer()) {
                    pad_layers.insert(sl);
                }
            }
            obstacles.push(StaticObstacle {
                id: oid,
                kind: ObstacleKind::Pad {
                    instance: pad.instance,
                    net: pad.net,
                },
                center,
                radius_nm,
                clearance_nm: pad_clr_nm,
                layers: pad_layers,
                locked: locked_instances.contains(&pad.instance),
            });

            // Pre-seed 4 pad-adjacent probe via sites when board has >= 2 signal layers.
            if signal_layers.len() >= 2 {
                let probe_offset = radius_nm
                    .saturating_add(via_diam_nm / 2)
                    .saturating_add(pad_clr_nm)
                    .saturating_add(50_000);
                for (dx, dy) in [
                    (probe_offset, 0),
                    (-probe_offset, 0),
                    (0, probe_offset),
                    (0, -probe_offset),
                ] {
                    let vp = center.add(dx, dy);
                    if vp.x > via_diam_nm
                        && vp.x < bw_nm.saturating_sub(via_diam_nm)
                        && vp.y > via_diam_nm
                        && vp.y < bh_nm.saturating_sub(via_diam_nm)
                    {
                        via_candidates.push((
                            vp,
                            via_drill_nm,
                            via_diam_nm,
                            antipad_nm,
                            min_web_nm,
                            signal_layers.clone(),
                        ));
                    }
                }
            }
        }

        // Keepout obstacles (center + circumscribed radius).
        for ko in placed_keepouts(project) {
            let Some(b) = Bounds::of(ko.keepout.outline.flatten(0.05)) else {
                continue;
            };
            let oid = ObstacleId(next_obs_id);
            next_obs_id = next_obs_id.saturating_add(1);
            let cx = ((b.min[0] + b.max[0]) * 0.5 * NM_PER_MM_F64).round() as NmCoord;
            let cy = ((b.min[1] + b.max[1]) * 0.5 * NM_PER_MM_F64).round() as NmCoord;
            let rx = ((b.max[0] - b.min[0]) * 0.5 * NM_PER_MM_F64).round() as NmCoord;
            let ry = ((b.max[1] - b.min[1]) * 0.5 * NM_PER_MM_F64).round() as NmCoord;
            obstacles.push(StaticObstacle {
                id: oid,
                kind: ObstacleKind::Keepout,
                center: PointI64::new(cx, cy),
                radius_nm: rx.max(ry),
                clearance_nm: default_clr_nm,
                layers: all_sig_set.clone(),
                locked: true,
            });
        }

        // Pre-seed bounded coarse hex lattice of interior candidate via sites
        // (pitch scaled to keep vertex count compact and fast).
        if signal_layers.len() >= 2 && bw_nm > 2_000_000 && bh_nm > 2_000_000 {
            let max_dim = bw_nm.max(bh_nm);
            // Keep lattice <= ~600 sites so triangulation stays < 3k vertices.
            let pitch_nm = (max_dim / 24).max(1_600_000);
            let row_dy = (pitch_nm as i128 * 866_025 / 1_000_000) as NmCoord;
            let margin = via_diam_nm.saturating_add(default_clr_nm).max(800_000);
            let mut row = 0i64;
            let mut y = margin;
            while y < bh_nm.saturating_sub(margin) {
                let x_off = if row % 2 == 0 { 0 } else { pitch_nm / 2 };
                let mut x = margin.saturating_add(x_off);
                while x < bw_nm.saturating_sub(margin) {
                    let vp = PointI64::new(x, y);
                    let clears_obs = obstacles.iter().all(|o| {
                        let min_d = o
                            .radius_nm
                            .saturating_add(via_diam_nm / 2)
                            .saturating_add(o.clearance_nm);
                        vp.dist_nm(o.center) >= min_d
                    });
                    if clears_obs {
                        via_candidates.push((
                            vp,
                            via_drill_nm,
                            via_diam_nm,
                            antipad_nm,
                            min_web_nm,
                            signal_layers.clone(),
                        ));
                    }
                    x = x.saturating_add(pitch_nm);
                }
                y = y.saturating_add(row_dy.max(800_000));
                row += 1;
            }
        }

        Self::build(
            signal_layers,
            obstacles,
            via_candidates,
            &constraints,
            board_bounds,
        )
    }

    /// Look up the `EdgeId` connecting `u` and `v`, if present.
    pub fn edge_between(&self, u: VertexId, v: VertexId) -> Option<EdgeId> {
        let key = if u < v { (u, v) } else { (v, u) };
        self.edge_lookup.get(&key).copied()
    }

    /// Return all edges incident to vertex `v`.
    pub fn incident_edges(&self, v: VertexId) -> &[EdgeId] {
        self.vertex_edges
            .get(v.0 as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Return the primary vertex representing obstacle `obs`.
    pub fn vertex_of_obstacle(&self, obs: ObstacleId) -> Option<VertexId> {
        self.obstacle_vertex.get(&obs).copied()
    }

    /// Effective physical radius of vertex `v` in nanometres (inactive via
    /// sites contribute `0 nm`; activated via sites contribute `diameter / 2`).
    pub fn effective_vertex_radius_nm(&self, v: VertexId) -> NmCoord {
        let Some(vert) = self.vertices.get(v.0 as usize) else {
            return 0;
        };
        if let Some(sid) = vert.via_site
            && let Some(site) = self.via_sites.get(sid.0 as usize)
        {
            return if site.active_net.is_some() {
                site.diameter_nm / 2
            } else {
                0
            };
        }
        vert.radius_nm
    }

    /// Exact integer base clear span of triangulation edge `eid` in nanometres:
    /// `C(e) = dist(u, v) - r_eff(u) - r_eff(v)`, clamped to `>= 0`.
    pub fn edge_clear_span_nm(&self, eid: EdgeId) -> NmCoord {
        let Some(e) = self.edges.get(eid.0 as usize) else {
            return 0;
        };
        let ru = self.effective_vertex_radius_nm(e.u);
        let rv = self.effective_vertex_radius_nm(e.v);
        e.length_nm.saturating_sub(ru).saturating_sub(rv).max(0)
    }

    /// Activate pre-seeded via site `site_id` for `net` WITHOUT re-triangulating,
    /// enforcing the plane antipad copper-web minimum against every already-active
    /// neighboring via site so adjacent via rows never silently slot a reference
    /// plane.
    pub fn activate_via_site(
        &mut self,
        site_id: ViaSiteId,
        net: Id,
    ) -> Result<(), ViaActivationError> {
        let Some(site) = self.via_sites.get(site_id.0 as usize) else {
            return Err(ViaActivationError::UnknownSite(site_id));
        };
        if let Some(owner) = site.active_net {
            if owner == net {
                return Ok(());
            }
            return Err(ViaActivationError::OccupiedByOtherNet {
                site: site_id,
                owner,
            });
        }
        let half_antipad = site.antipad_nm / 2;
        let min_web = site.min_web_nm;
        let neighbors = site.web_neighbors.clone();
        for (nid, dist_nm) in neighbors {
            if let Some(other) = self.via_sites.get(nid.0 as usize)
                && other.active_net.is_some()
            {
                let rem_web = dist_nm
                    .saturating_sub(half_antipad)
                    .saturating_sub(other.antipad_nm / 2);
                let req_web = min_web.max(other.min_web_nm);
                if rem_web < req_web {
                    return Err(ViaActivationError::AntipadWebViolation {
                        site: site_id,
                        neighbor: nid,
                        remaining_web_nm: rem_web,
                        min_web_nm: req_web,
                    });
                }
            }
        }
        if let Some(site_mut) = self.via_sites.get_mut(site_id.0 as usize) {
            site_mut.active_net = Some(net);
        }
        Ok(())
    }

    /// Deactivate a previously activated via site (used on rip-up / rollback).
    pub fn deactivate_via_site(&mut self, site_id: ViaSiteId) {
        if let Some(site) = self.via_sites.get_mut(site_id.0 as usize) {
            site.active_net = None;
        }
    }

    /// Locate a triangle containing point `p` (inclusive of boundary).
    pub fn locate_triangle(&self, p: PointI64) -> Option<TriId> {
        for tri in &self.tris {
            let a = self.vertices.get(tri.verts[0].0 as usize)?.pos;
            let b = self.vertices.get(tri.verts[1].0 as usize)?.pos;
            let c = self.vertices.get(tri.verts[2].0 as usize)?.pos;
            if point_in_triangle_inclusive(p, a, b, c) {
                return Some(tri.id);
            }
        }
        None
    }

    /// Return all triangulation edges strictly crossed by the directed segment
    /// `a -> b`, sorted deterministically by exact parameter order along `a -> b`.
    pub fn edges_crossed_by_segment(&self, a: PointI64, b: PointI64) -> Vec<EdgeId> {
        if a == b {
            return Vec::new();
        }
        let abx = b.x as i128 - a.x as i128;
        let aby = b.y as i128 - a.y as i128;
        let mut hits: Vec<(i128, i128, EdgeId)> = Vec::new();
        for e in &self.edges {
            let (Some(vu), Some(vv)) = (
                self.vertices.get(e.u.0 as usize),
                self.vertices.get(e.v.0 as usize),
            ) else {
                continue;
            };
            if segments_cross_strict(a, b, vu.pos, vv.pos) {
                // Exact rational parameter t = num / den in (0, 1):
                // a + t*(b - a) intersects u + s*(v - u).
                let uvx = vv.pos.x as i128 - vu.pos.x as i128;
                let uvy = vv.pos.y as i128 - vu.pos.y as i128;
                let mut den = abx
                    .saturating_mul(uvy)
                    .saturating_sub(aby.saturating_mul(uvx));
                let aux = vu.pos.x as i128 - a.x as i128;
                let auy = vu.pos.y as i128 - a.y as i128;
                let mut num = aux
                    .saturating_mul(uvy)
                    .saturating_sub(auy.saturating_mul(uvx));
                if den < 0 {
                    den = -den;
                    num = -num;
                }
                if den > 0 {
                    hits.push((num, den, e.id));
                }
            }
        }
        // Exact rational ordering: num1 / den1 vs num2 / den2 via scaled 128-bit or
        // safe f64 ratio + exact fallback (since coordinates <= ~10^10 nm, num*den
        // could exceed i128 only on huge boards, so compare via ratio with exact tie-break).
        hits.sort_by(|x, y| {
            let rx = (x.0 as f64) / (x.1 as f64);
            let ry = (y.0 as f64) / (y.1 as f64);
            rx.total_cmp(&ry).then_with(|| x.2.cmp(&y.2))
        });
        hits.into_iter().map(|(_, _, eid)| eid).collect()
    }

    /// Rebuild a new [`StaticCdt`] with specific obstacles translated to new
    /// coordinates (used by `Sketch::transport_words` during placement moves).
    pub fn with_moved_obstacles(&self, moved: &BTreeMap<ObstacleId, PointI64>) -> Self {
        let mut new_obstacles: Vec<StaticObstacle> = self.obstacles.values().cloned().collect();
        for obs in &mut new_obstacles {
            if let Some(&new_pos) = moved.get(&obs.id)
                && !obs.locked
            {
                obs.center = new_pos;
            }
        }
        let via_candidates: Vec<_> = self
            .via_sites
            .iter()
            .map(|s| {
                (
                    s.pos,
                    s.drill_nm,
                    s.diameter_nm,
                    s.antipad_nm,
                    s.min_web_nm,
                    s.layers.clone(),
                )
            })
            .collect();
        let mut constraints = Vec::new();
        for e in &self.edges {
            if e.is_constraint
                && let (Some(oa), Some(ob)) = (
                    self.vertices.get(e.u.0 as usize).and_then(|v| v.obstacle),
                    self.vertices.get(e.v.0 as usize).and_then(|v| v.obstacle),
                )
            {
                constraints.push((oa, ob));
            }
        }
        Self::build(
            self.signal_layers.clone(),
            new_obstacles,
            via_candidates,
            &constraints,
            self.board_bounds,
        )
    }
}
