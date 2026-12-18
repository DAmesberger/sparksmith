//! Galvanic isolation domain partitioning, barrier-bridge straddling, and
//! automatic all-layers copper moat synthesis (`plan::isolation`).
//!
//! Strictly structural (`no-builtin-data` compliant): isolation domains and
//! barrier components are derived exclusively from `ClassClearance { isolation: true }`
//! rules, resolved net-class memberships, electrical connectivity, and package
//! pad geometry — NEVER from hardcoded manufacturer part numbers.
//!
//! Hard invariants enforced:
//! 1. Disjoint net/component partition into `Primary` and `Isolated(k)` domains.
//! 2. Valid galvanic barrier components (digital isolators, optocouplers,
//!    isolated DC-DC / transformer drivers, transformers) straddle the
//!    separating moat boundary perpendicularly with primary pads strictly on
//!    the Primary side and isolated pads strictly on the Isolated side.
//! 3. All-layers (`KeepoutLayers::All`) moat keepout polygons forbid tracks,
//!    vias, and copper fills continuously across the boundary and forbid pad
//!    placement everywhere except the body-straddle span of verified barriers.
//! 4. Hard verifier [`verify_isolation`] rejects ANY non-barrier part, trace,
//!    via, or pour crossing or encroaching into an isolation moat.
//! 5. Locked placements are strictly immutable (`0 nm / 0 mdeg`).
use super::place::{LocalPartFootprint, Pose, is_placement_locked};
use crate::diagnostics::{Error, Result};
use crate::geometry::{
    Bounds, Point, Transform2, distance, polygon_contains, polygons_overlap,
    polyline_polygon_distance, segment_distance,
};
use crate::ids::{Id, TerminalId};
use crate::instances;
use crate::layout::arrange::PartMove;
use crate::layout::fill::{self, FillCommand};
use crate::layout::placement_transform;
use crate::library::{Outline, Segment};
use crate::model::board::flatten;
use crate::model::fill::{KeepoutLayers, KeepoutRules, KeepoutSpec};
use crate::model::{Layer, Project};
use crate::rules::NetClassId;
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Stable provenance name prefix for auto-synthesized isolation moat keepouts.
pub const ISOLATION_MOAT_PREFIX: &str = "sparksmith:isolation_moat:";

/// Geometric tolerance (mm) for half-space and moat boundary comparisons.
const ISO_EPS_MM: f64 = 1e-4;

/// Chord flattening tolerance (mm) for pad and fill outlines.
const ISO_FLATTEN_MM: f64 = 0.05;

/// Galvanic isolation domain assigned to a net, net class, or single-domain part.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", content = "index", rename_all = "snake_case")]
pub enum IsolationDomain {
    /// Reference primary domain (lowest canonical domain index).
    Primary,
    /// Disjoint galvanically isolated domain `k` (`1, 2, ...`).
    Isolated(u32),
    /// Unclassified / floating island not electrically tied to any isolated class.
    #[default]
    Unassigned,
}

impl IsolationDomain {
    /// Whether this domain participates in galvanic isolation partitioning.
    pub fn is_assigned(self) -> bool {
        !matches!(self, Self::Unassigned)
    }
}

impl std::fmt::Display for IsolationDomain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Primary => f.write_str("primary"),
            Self::Isolated(k) => write!(f, "isolated-{k}"),
            Self::Unassigned => f.write_str("unassigned"),
        }
    }
}

/// Terminal & pad geometry belonging to one domain side of a barrier component.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BarrierPadGroup {
    pub domain: IsolationDomain,
    pub terminals: Vec<TerminalId>,
    /// Centroid of this domain's pads in footprint datum-local mm.
    pub local_centroid_mm: [f64; 2],
    /// Pad center coordinates in footprint datum-local mm.
    pub local_pads_mm: Vec<[f64; 2]>,
}

/// A structurally verified galvanic isolation barrier component (e.g., digital
/// isolator, optocoupler, transformer, or isolated DC-DC driver).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BarrierBridge {
    pub instance: Id,
    pub designator: String,
    pub primary_domain: IsolationDomain,
    pub isolated_domain: IsolationDomain,
    pub primary_group: BarrierPadGroup,
    pub isolated_group: BarrierPadGroup,
    pub required_clearance_nm: Nm,
    /// Minimum edge-to-edge or center-to-center pad distance between the two
    /// domain terminal groups in mm.
    pub package_pad_gap_mm: f64,
    /// Unit vector in footprint datum-local space pointing from primary pads
    /// toward isolated pads.
    pub bridge_axis_local: [f64; 2],
    /// Midpoint between primary and isolated pad hulls in datum-local mm.
    pub pad_midpoint_local_mm: [f64; 2],
    /// True when the package's physical pad separation satisfies the declared
    /// isolation clearance rule.
    pub creepage_sufficient: bool,
}

/// Structural isolation classification of one circuit component.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum IsolationComponentRole {
    /// Component belongs exclusively to one isolation domain (or unassigned).
    SingleDomain { domain: IsolationDomain },
    /// Component bridges two mutually isolated domains as a physical barrier.
    BarrierBridge(BarrierBridge),
    /// Component touches mutually isolated domains without separable pad groups
    /// (refused for automatic straddling; reported as a hard error).
    UnverifiedMixedDomain {
        domains: Vec<IsolationDomain>,
        reason: String,
    },
}

/// Axis orientation of a synthesized galvanic isolation moat boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoatOrientation {
    /// Vertical boundary line `x = split_mm`; normal is `[+1, 0]` or `[-1, 0]`.
    Vertical,
    /// Horizontal boundary line `y = split_mm`; normal is `[0, +1]` or `[0, -1]`.
    Horizontal,
}

/// Solved separating moat boundary between two mutually isolated domains.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MoatBoundary {
    pub index: usize,
    pub primary_domain: IsolationDomain,
    pub isolated_domain: IsolationDomain,
    pub orientation: MoatOrientation,
    /// Coordinate along the normal axis (`x` for Vertical, `y` for Horizontal), mm.
    pub split_mm: f64,
    /// Unit normal vector pointing strictly from `primary_domain` to `isolated_domain`.
    pub normal: [f64; 2],
    /// Required isolation moat width in integer nanometres.
    pub width_nm: Nm,
    /// Span start along the tangent axis (board edge to board edge), mm.
    pub span_min_mm: f64,
    /// Span end along the tangent axis, mm.
    pub span_max_mm: f64,
    /// Axis-aligned bounding rectangle of the moat strip in board mm.
    pub moat_min_mm: [f64; 2],
    pub moat_max_mm: [f64; 2],
    /// Valid barrier component instances assigned to straddle this boundary.
    pub barrier_instances: Vec<Id>,
}

impl MoatBoundary {
    /// Signed distance (mm) from point `p` to the moat centerline:
    /// negative on the `primary_domain` side, positive on the `isolated_domain` side.
    pub fn signed_distance_mm(&self, p: Point) -> f64 {
        match self.orientation {
            MoatOrientation::Vertical => (p[0] - self.split_mm) * self.normal[0],
            MoatOrientation::Horizontal => (p[1] - self.split_mm) * self.normal[1],
        }
    }

    /// Half-width of the moat in mm.
    pub fn half_width_mm(&self) -> f64 {
        self.width_nm.to_mm_f64() * 0.5
    }

    /// Moat bounding box.
    pub fn bounds(&self) -> Bounds {
        Bounds {
            min: self.moat_min_mm,
            max: self.moat_max_mm,
        }
    }

    /// Closed 4-corner CCW polygon of the moat strip in board mm.
    pub fn polygon(&self) -> Vec<Point> {
        let [x0, y0] = self.moat_min_mm;
        let [x1, y1] = self.moat_max_mm;
        vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    }

    /// Point on the moat centerline at tangent coordinate `s_mm`.
    pub fn centerline_point(&self, s_mm: f64) -> Point {
        match self.orientation {
            MoatOrientation::Vertical => [self.split_mm, s_mm],
            MoatOrientation::Horizontal => [s_mm, self.split_mm],
        }
    }

    /// Tangent coordinate of point `p` along the moat axis.
    pub fn tangent_coord(&self, p: Point) -> f64 {
        match self.orientation {
            MoatOrientation::Vertical => p[1],
            MoatOrientation::Horizontal => p[0],
        }
    }
}

/// Complete galvanic isolation analysis and moat plan for a project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IsolationPlan {
    /// Required isolation clearance between domain pairs `(d_a, d_b)` (`d_a < d_b`).
    pub domain_clearances_nm: BTreeMap<(IsolationDomain, IsolationDomain), Nm>,
    pub domains_by_class: BTreeMap<NetClassId, IsolationDomain>,
    pub domains_by_net: BTreeMap<Id, IsolationDomain>,
    pub component_roles: BTreeMap<Id, IsolationComponentRole>,
    pub boundaries: Vec<MoatBoundary>,
    pub structural_shorts: Vec<IsolationViolation>,
}

impl IsolationPlan {
    /// Whether the project declares any galvanic isolation rules.
    pub fn has_isolation(&self) -> bool {
        !self.domain_clearances_nm.is_empty()
    }

    /// Set of all verified barrier bridge instance IDs (exempted from pad-keepout
    /// courtyard rejection while still forbidden from placing pads inside moats).
    pub fn barrier_instance_ids(&self) -> BTreeSet<Id> {
        self.component_roles
            .iter()
            .filter_map(|(&id, role)| {
                matches!(role, IsolationComponentRole::BarrierBridge(_)).then_some(id)
            })
            .collect()
    }
}

/// Structured galvanic isolation violation emitted by [`analyze_isolation`] or
/// [`verify_isolation`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IsolationViolation {
    DomainShort {
        detail: String,
    },
    UnverifiedMixedComponent {
        instance: Id,
        designator: String,
        reason: String,
    },
    InsufficientPackageCreepage {
        instance: Id,
        designator: String,
        pad_gap_mm: f64,
        required_mm: f64,
    },
    NonBarrierCrossesMoat {
        instance: Id,
        designator: String,
        domain: IsolationDomain,
        boundary_index: usize,
    },
    NonBarrierWrongSide {
        instance: Id,
        designator: String,
        domain: IsolationDomain,
        boundary_index: usize,
        signed_distance_mm: f64,
    },
    BarrierDoesNotStraddle {
        instance: Id,
        designator: String,
        boundary_index: usize,
        detail: String,
    },
    BarrierPadsInsideMoat {
        instance: Id,
        designator: String,
        boundary_index: usize,
        detail: String,
    },
    TrackCrossesMoat {
        track_id: Id,
        net_id: Id,
        boundary_index: usize,
    },
    ViaInsideMoat {
        via_id: Id,
        net_id: Id,
        boundary_index: usize,
    },
    FillCrossesMoat {
        fill_id: Id,
        net_id: Id,
        boundary_index: usize,
    },
}

/// Hard placement & layout verification report returned by [`verify_isolation`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IsolationVerificationReport {
    pub passed: bool,
    pub violations: Vec<IsolationViolation>,
    pub checked_components: usize,
    pub checked_barriers: usize,
    pub checked_tracks: usize,
    pub checked_vias: usize,
    pub checked_fills: usize,
}

/// Output of [`plan_isolation_layout`]: synthesized all-layers moat keepouts
/// plus barrier-straddling and domain-separation moves for unlocked parts.
#[derive(Clone, Debug, Default)]
pub struct IsolationLayoutPlan {
    pub keepouts: Vec<KeepoutSpec>,
    pub barrier_moves: Vec<PartMove>,
    pub domain_moves: Vec<PartMove>,
}

/// Analyze `project` structurally to partition nets and components into
/// galvanic isolation domains, identify barrier bridges, and compute separating
/// moat boundaries.
pub fn analyze_isolation(project: &Project) -> IsolationPlan {
    let mut plan = IsolationPlan::default();

    // 1. Collect all isolation class-clearance rules (`isolation == true`).
    let iso_rules: Vec<(NetClassId, NetClassId, Nm)> = project
        .rules
        .class_clearances
        .iter()
        .filter(|c| c.isolation && c.a != c.b && c.nm > Nm::ZERO)
        .map(|c| {
            let (lo, hi) = if c.a <= c.b { (c.a, c.b) } else { (c.b, c.a) };
            (lo, hi, c.nm)
        })
        .collect();
    if iso_rules.is_empty() {
        return plan;
    }

    // Build adjacency of mutually isolated net classes.
    let mut isolated_classes: BTreeSet<NetClassId> = BTreeSet::new();
    let mut class_iso_clearance: BTreeMap<(NetClassId, NetClassId), Nm> = BTreeMap::new();
    for &(a, b, nm) in &iso_rules {
        isolated_classes.insert(a);
        isolated_classes.insert(b);
        let entry = class_iso_clearance.entry((a, b)).or_insert(nm);
        if nm > *entry {
            *entry = nm;
        }
    }

    // Deterministically assign each participating NetClassId to a domain:
    // lowest canonical NetClassId (or class named primary/gnd/lv) gets Primary,
    // each other class mutually isolated from an existing domain gets Isolated(k).
    let mut ordered_classes: Vec<NetClassId> = isolated_classes.iter().copied().collect();
    ordered_classes.sort_by(|&a, &b| {
        let name_a = project
            .rules
            .class(a)
            .map(|c| c.name.to_ascii_lowercase())
            .unwrap_or_default();
        let name_b = project
            .rules
            .class(b)
            .map(|c| c.name.to_ascii_lowercase())
            .unwrap_or_default();
        let pri_a = usize::from(!(name_a.contains("pri") || name_a.contains("primary")));
        let pri_b = usize::from(!(name_b.contains("pri") || name_b.contains("primary")));
        pri_a.cmp(&pri_b).then_with(|| a.cmp(&b))
    });

    let mut next_iso_idx = 1u32;
    let mut domains_by_class: BTreeMap<NetClassId, IsolationDomain> = BTreeMap::new();
    for &cid in &ordered_classes {
        if domains_by_class.is_empty() {
            domains_by_class.insert(cid, IsolationDomain::Primary);
            continue;
        }
        // Check if `cid` can share an existing domain (not isolated from any class in it).
        let mut assigned: Option<IsolationDomain> = None;
        let existing_domains: BTreeSet<IsolationDomain> =
            domains_by_class.values().copied().collect();
        for dom in existing_domains {
            let conflicts = domains_by_class.iter().any(|(&other_c, &other_d)| {
                other_d == dom && is_class_pair_isolated(&class_iso_clearance, cid, other_c)
            });
            if !conflicts {
                assigned = Some(dom);
                break;
            }
        }
        let dom = assigned.unwrap_or_else(|| {
            let d = IsolationDomain::Isolated(next_iso_idx);
            next_iso_idx = next_iso_idx.saturating_add(1);
            d
        });
        domains_by_class.insert(cid, dom);
    }

    // Aggregate domain-pair required clearances.
    let mut domain_clearances_nm: BTreeMap<(IsolationDomain, IsolationDomain), Nm> =
        BTreeMap::new();
    for (&(ca, cb), &nm) in &class_iso_clearance {
        if let (Some(&da), Some(&db)) = (domains_by_class.get(&ca), domains_by_class.get(&cb))
            && da != db
        {
            let key = if da <= db { (da, db) } else { (db, da) };
            let entry = domain_clearances_nm.entry(key).or_insert(nm);
            if nm > *entry {
                *entry = nm;
            }
        }
    }

    // 2. Seed explicit net domains from `project.rules.class_of`.
    let mut explicit_net_domain: BTreeMap<Id, IsolationDomain> = BTreeMap::new();
    for net in &project.nets {
        if let Some(cid) = project.rules.class_of(net.id, &net.name)
            && let Some(&dom) = domains_by_class.get(&cid)
        {
            explicit_net_domain.insert(net.id, dom);
        }
    }

    // Build component <-> net incidence maps.
    let mut inst_nets: BTreeMap<Id, Vec<(TerminalId, Id)>> = BTreeMap::new();
    let mut net_insts: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for net in &project.nets {
        let mut seen_insts = BTreeSet::new();
        for ep in &net.terminals {
            inst_nets
                .entry(ep.instance)
                .or_default()
                .push((ep.terminal, net.id));
            if seen_insts.insert(ep.instance) {
                net_insts.entry(net.id).or_default().push(ep.instance);
            }
        }
    }

    // 3. Identify candidate multi-domain components (cut vertices / barrier bridges):
    //    any component directly touching nets from >= 2 distinct explicitly isolated domains.
    let mut multi_domain_insts: BTreeSet<Id> = BTreeSet::new();
    for (&inst_id, terms) in &inst_nets {
        let doms: BTreeSet<IsolationDomain> = terms
            .iter()
            .filter_map(|&(_, nid)| explicit_net_domain.get(&nid).copied())
            .collect();
        if doms.len() >= 2 {
            multi_domain_insts.insert(inst_id);
        }
    }

    // 4. Propagate domains across the remaining bipartite graph `(V \ multi_domain_insts, N)`.
    let mut domains_by_net: BTreeMap<Id, IsolationDomain> = BTreeMap::new();
    let mut single_domain_inst: BTreeMap<Id, IsolationDomain> = BTreeMap::new();
    let mut visited_nets: BTreeSet<Id> = BTreeSet::new();
    let mut structural_shorts: Vec<IsolationViolation> = Vec::new();

    for net in &project.nets {
        if !visited_nets.insert(net.id) {
            continue;
        }
        let mut comp_nets: Vec<Id> = Vec::new();
        let mut comp_insts: Vec<Id> = Vec::new();
        let mut visited_insts: BTreeSet<Id> = BTreeSet::new();
        let mut queue: VecDeque<Id> = VecDeque::new();
        queue.push_back(net.id);

        while let Some(nid) = queue.pop_front() {
            comp_nets.push(nid);
            if let Some(insts) = net_insts.get(&nid) {
                for &inst_id in insts {
                    if multi_domain_insts.contains(&inst_id) || !visited_insts.insert(inst_id) {
                        continue;
                    }
                    comp_insts.push(inst_id);
                    if let Some(terms) = inst_nets.get(&inst_id) {
                        for &(_, next_nid) in terms {
                            if visited_nets.insert(next_nid) {
                                queue.push_back(next_nid);
                            }
                        }
                    }
                }
            }
        }

        let seeded: BTreeSet<IsolationDomain> = comp_nets
            .iter()
            .filter_map(|nid| explicit_net_domain.get(nid).copied())
            .collect();
        let assigned_dom = match seeded.len() {
            0 => IsolationDomain::Unassigned,
            1 => seeded
                .iter()
                .next()
                .copied()
                .unwrap_or(IsolationDomain::Unassigned),
            _ => {
                // Two mutually isolated domains are shorted together through non-barrier components!
                let names: Vec<String> = comp_nets
                    .iter()
                    .take(6)
                    .map(|&nid| project.net_name(nid).to_string())
                    .collect();
                let dom_list: Vec<String> = seeded.iter().map(ToString::to_string).collect();
                structural_shorts.push(IsolationViolation::DomainShort {
                    detail: format!(
                        "mutually isolated domains [{}] are electrically connected via non-barrier nets [{}]",
                        dom_list.join(", "),
                        names.join(", ")
                    ),
                });
                seeded
                    .iter()
                    .next()
                    .copied()
                    .unwrap_or(IsolationDomain::Primary)
            }
        };

        for nid in comp_nets {
            domains_by_net.insert(nid, assigned_dom);
        }
        for inst_id in comp_insts {
            single_domain_inst.insert(inst_id, assigned_dom);
        }
    }

    // 5. Classify every component instance in the project.
    let mut component_roles: BTreeMap<Id, IsolationComponentRole> = BTreeMap::new();
    for inst in &project.instances {
        if multi_domain_insts.contains(&inst.id) {
            let role = classify_barrier_component(
                project,
                inst.id,
                &inst.designator,
                &inst_nets,
                &domains_by_net,
                &domain_clearances_nm,
            );
            component_roles.insert(inst.id, role);
        } else {
            let dom = single_domain_inst
                .get(&inst.id)
                .copied()
                .unwrap_or(IsolationDomain::Unassigned);
            component_roles.insert(
                inst.id,
                IsolationComponentRole::SingleDomain { domain: dom },
            );
        }
    }

    // 6. Synthesize separating moat boundaries for every isolated domain pair.
    let mut boundaries: Vec<MoatBoundary> = Vec::new();
    for (idx, (&(dom_a, dom_b), &width_nm)) in domain_clearances_nm.iter().enumerate() {
        if let Some(boundary) =
            solve_moat_boundary(project, idx, dom_a, dom_b, width_nm, &component_roles)
        {
            boundaries.push(boundary);
        }
    }

    plan.domain_clearances_nm = domain_clearances_nm;
    plan.domains_by_class = domains_by_class;
    plan.domains_by_net = domains_by_net;
    plan.component_roles = component_roles;
    plan.boundaries = boundaries;
    plan.structural_shorts = structural_shorts;
    plan
}

fn is_class_pair_isolated(
    map: &BTreeMap<(NetClassId, NetClassId), Nm>,
    a: NetClassId,
    b: NetClassId,
) -> bool {
    if a == b {
        return false;
    }
    let key = if a <= b { (a, b) } else { (b, a) };
    map.contains_key(&key)
}

/// Structurally inspect a multi-domain component's footprint pads to decide if
/// it is a valid galvanic isolation barrier bridge or an unverified mixed part.
fn classify_barrier_component(
    project: &Project,
    instance: Id,
    designator: &str,
    inst_nets: &BTreeMap<Id, Vec<(TerminalId, Id)>>,
    domains_by_net: &BTreeMap<Id, IsolationDomain>,
    domain_clearances_nm: &BTreeMap<(IsolationDomain, IsolationDomain), Nm>,
) -> IsolationComponentRole {
    let Some(terms) = inst_nets.get(&instance) else {
        return IsolationComponentRole::SingleDomain {
            domain: IsolationDomain::Unassigned,
        };
    };

    // Map terminals to their resolved isolation domain.
    let mut terms_by_dom: BTreeMap<IsolationDomain, Vec<TerminalId>> = BTreeMap::new();
    for &(tid, nid) in terms {
        if let Some(&dom) = domains_by_net.get(&nid)
            && dom.is_assigned()
        {
            let entry = terms_by_dom.entry(dom).or_default();
            if !entry.contains(&tid) {
                entry.push(tid);
            }
        }
    }

    let distinct_doms: Vec<IsolationDomain> = terms_by_dom.keys().copied().collect();
    if distinct_doms.len() < 2 {
        return IsolationComponentRole::SingleDomain {
            domain: distinct_doms
                .first()
                .copied()
                .unwrap_or(IsolationDomain::Unassigned),
        };
    }
    if distinct_doms.len() > 2 {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: "component connects more than two isolated domains".into(),
        };
    }

    let (dom_a, dom_b) = (distinct_doms[0], distinct_doms[1]);
    let key = if dom_a <= dom_b {
        (dom_a, dom_b)
    } else {
        (dom_b, dom_a)
    };
    let required_clearance_nm = domain_clearances_nm.get(&key).copied().unwrap_or(Nm::ZERO);

    // Resolve footprint local pad positions for every terminal in each domain.
    let Some(inst) = project.instance(instance) else {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: "instance record not found".into(),
        };
    };
    let Ok(resolved) = instances::resolve(&project.library, inst) else {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: "failed to resolve library definition".into(),
        };
    };
    let Some(physical) = resolved.physical else {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: "component has no physical footprint".into(),
        };
    };

    let footprint = &physical.footprint.definition;
    let binding = &physical.binding.definition;
    let datum = &footprint.datum;
    let to_datum =
        Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(&Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: -datum.rotation_deg(),
            mirror: false,
        });

    let mut term_to_local_pads: BTreeMap<TerminalId, Vec<(Point, Vec<Point>)>> = BTreeMap::new();
    for pad in &footprint.pads {
        let Some(pkg_t) = pad.terminal else {
            continue;
        };
        let Some(comp_t) = binding.terminal_of(pkg_t) else {
            continue;
        };
        let pad_t = pad.frame().then(&to_datum);
        let center = pad_t.apply([0.0, 0.0]);
        let ring = pad
            .shape
            .outline(0.02)
            .transformed(&pad_t)
            .flatten(ISO_FLATTEN_MM);
        term_to_local_pads
            .entry(comp_t)
            .or_default()
            .push((center, ring));
    }

    let collect_group = |dom: IsolationDomain| -> (Vec<TerminalId>, Vec<Point>, Vec<Vec<Point>>) {
        let tids = terms_by_dom.get(&dom).cloned().unwrap_or_default();
        let mut centers = Vec::new();
        let mut rings = Vec::new();
        for &t in &tids {
            if let Some(ps) = term_to_local_pads.get(&t) {
                for (c, r) in ps {
                    centers.push(*c);
                    rings.push(r.clone());
                }
            }
        }
        (tids, centers, rings)
    };

    let (tids_a, pads_a, rings_a) = collect_group(dom_a);
    let (tids_b, pads_b, rings_b) = collect_group(dom_b);
    if pads_a.is_empty() || pads_b.is_empty() {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: "missing physical pads for one or both isolated domains".into(),
        };
    }

    let cent_a = centroid(&pads_a);
    let cent_b = centroid(&pads_b);
    let dx = cent_b[0] - cent_a[0];
    let dy = cent_b[1] - cent_a[1];
    let axis_len = dx.hypot(dy);
    if axis_len < 0.25 {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: format!(
                "domain pad centroids are interleaved (separation {axis_len:.3} mm < 0.25 mm)"
            ),
        };
    }

    // Snap bridge axis to the dominant cardinal axis if nearly axis-aligned,
    // otherwise keep the exact unit vector.
    let raw_axis = [dx / axis_len, dy / axis_len];
    let bridge_axis_local = if raw_axis[0].abs() >= raw_axis[1].abs() {
        [raw_axis[0].signum(), 0.0]
    } else {
        [0.0, raw_axis[1].signum()]
    };

    // Check linear separability along `bridge_axis_local`!
    let proj = |p: Point| p[0] * bridge_axis_local[0] + p[1] * bridge_axis_local[1];
    let mut max_a = f64::NEG_INFINITY;
    for ring in &rings_a {
        for &p in ring {
            max_a = max_a.max(proj(p));
        }
    }
    let mut min_b = f64::INFINITY;
    for ring in &rings_b {
        for &p in ring {
            min_b = min_b.min(proj(p));
        }
    }
    let sep_gap_mm = min_b - max_a;
    if sep_gap_mm <= 0.05 {
        return IsolationComponentRole::UnverifiedMixedDomain {
            domains: distinct_doms,
            reason: format!(
                "pads of domains {dom_a} and {dom_b} are not linearly separable along bridge axis (gap {sep_gap_mm:.3} mm)"
            ),
        };
    }

    // Also compute exact minimum pairwise ring-to-ring distance between A pads and B pads.
    let mut min_ring_gap = sep_gap_mm;
    for ra in &rings_a {
        for rb in &rings_b {
            let d = ring_to_ring_distance(ra, rb);
            if d < min_ring_gap {
                min_ring_gap = d;
            }
        }
    }

    let required_mm = required_clearance_nm.to_mm_f64();
    let creepage_sufficient = min_ring_gap + 0.02 >= required_mm;

    // Exact midpoint along the bridge axis between the inner pad edges of A and B,
    // and transverse midpoint from the average of both centroids.
    let mid_along = 0.5 * (max_a + min_b);
    let perp = [-bridge_axis_local[1], bridge_axis_local[0]];
    let mid_perp = 0.5
        * ((cent_a[0] * perp[0] + cent_a[1] * perp[1])
            + (cent_b[0] * perp[0] + cent_b[1] * perp[1]));
    let pad_midpoint_local_mm = [
        bridge_axis_local[0] * mid_along + perp[0] * mid_perp,
        bridge_axis_local[1] * mid_along + perp[1] * mid_perp,
    ];

    IsolationComponentRole::BarrierBridge(BarrierBridge {
        instance,
        designator: designator.to_string(),
        primary_domain: dom_a,
        isolated_domain: dom_b,
        primary_group: BarrierPadGroup {
            domain: dom_a,
            terminals: tids_a,
            local_centroid_mm: cent_a,
            local_pads_mm: pads_a,
        },
        isolated_group: BarrierPadGroup {
            domain: dom_b,
            terminals: tids_b,
            local_centroid_mm: cent_b,
            local_pads_mm: pads_b,
        },
        required_clearance_nm,
        package_pad_gap_mm: min_ring_gap,
        bridge_axis_local,
        pad_midpoint_local_mm,
        creepage_sufficient,
    })
}

/// Solve an optimal board-spanning separating boundary line between `dom_a` and
/// `dom_b`, respecting locked placements in either domain and locked barriers.
fn solve_moat_boundary(
    project: &Project,
    index: usize,
    dom_a: IsolationDomain,
    dom_b: IsolationDomain,
    width_nm: Nm,
    roles: &BTreeMap<Id, IsolationComponentRole>,
) -> Option<MoatBoundary> {
    let board = project.board();
    let bb = board.bounds();
    let bw = bb.max[0] - bb.min[0];
    let bh = bb.max[1] - bb.min[1];
    if bw <= 1.0 || bh <= 1.0 {
        return None;
    }

    let mut pri_pts: Vec<(Point, bool)> = Vec::new();
    let mut iso_pts: Vec<(Point, bool)> = Vec::new();
    let mut barrier_instances: Vec<Id> = Vec::new();
    let mut locked_barriers: Vec<(Point, [f64; 2])> = Vec::new();

    for (&inst_id, role) in roles {
        let locked = is_placement_locked(project, inst_id);
        let pl = project.placement_of(inst_id);
        match role {
            IsolationComponentRole::SingleDomain { domain } if *domain == dom_a => {
                if let Some(p) = pl {
                    pri_pts.push((p.position_mm(), locked));
                }
            }
            IsolationComponentRole::SingleDomain { domain } if *domain == dom_b => {
                if let Some(p) = pl {
                    iso_pts.push((p.position_mm(), locked));
                }
            }
            IsolationComponentRole::BarrierBridge(b)
                if (b.primary_domain == dom_a && b.isolated_domain == dom_b)
                    || (b.primary_domain == dom_b && b.isolated_domain == dom_a) =>
            {
                barrier_instances.push(inst_id);
                if locked
                    && pl.is_some()
                    && let Some(fp_tr) = placement_world_transform(project, inst_id)
                {
                    let mid = fp_tr.apply(b.pad_midpoint_local_mm);
                    let a_pt = fp_tr.apply(b.primary_group.local_centroid_mm);
                    let b_pt = fp_tr.apply(b.isolated_group.local_centroid_mm);
                    let mut dx = b_pt[0] - a_pt[0];
                    let mut dy = b_pt[1] - a_pt[1];
                    if b.primary_domain != dom_a {
                        dx = -dx;
                        dy = -dy;
                    }
                    let len = dx.hypot(dy).max(1e-6);
                    locked_barriers.push((mid, [dx / len, dy / len]));
                }
            }
            _ => {}
        }
    }

    let width_mm = width_nm.to_mm_f64();
    let half_w = width_mm * 0.5;

    // Candidate 1: Locked barrier explicitly pins orientation & split coordinate.
    let (orientation, split_mm, normal) = if let Some(&(mid, axis)) = locked_barriers.first() {
        if axis[0].abs() >= axis[1].abs() {
            let s = if axis[0] >= 0.0 { 1.0 } else { -1.0 };
            (
                MoatOrientation::Vertical,
                mid[0].clamp(bb.min[0] + half_w + 0.5, bb.max[0] - half_w - 0.5),
                [s, 0.0],
            )
        } else {
            let s = if axis[1] >= 0.0 { 1.0 } else { -1.0 };
            (
                MoatOrientation::Horizontal,
                mid[1].clamp(bb.min[1] + half_w + 0.5, bb.max[1] - half_w - 0.5),
                [0.0, s],
            )
        }
    } else {
        // Choose between Vertical (x-split) and Horizontal (y-split) based on
        // locked anchors first, then placed domain centroids, then board aspect.
        let pri_anchor = weighted_anchor(&pri_pts);
        let iso_anchor = weighted_anchor(&iso_pts);

        match (pri_anchor, iso_anchor) {
            (Some(pa), Some(pb)) => {
                let dx = pb[0] - pa[0];
                let dy = pb[1] - pa[1];
                if dx.abs() >= dy.abs() {
                    let s = if dx >= 0.0 { 1.0 } else { -1.0 };
                    let split = choose_clean_split(
                        0.5 * (pa[0] + pb[0]),
                        bb.min[0] + half_w + 1.0,
                        bb.max[0] - half_w - 1.0,
                        &pri_pts,
                        &iso_pts,
                        0,
                        s,
                        half_w,
                    );
                    (MoatOrientation::Vertical, split, [s, 0.0])
                } else {
                    let s = if dy >= 0.0 { 1.0 } else { -1.0 };
                    let split = choose_clean_split(
                        0.5 * (pa[1] + pb[1]),
                        bb.min[1] + half_w + 1.0,
                        bb.max[1] - half_w - 1.0,
                        &pri_pts,
                        &iso_pts,
                        1,
                        s,
                        half_w,
                    );
                    (MoatOrientation::Horizontal, split, [0.0, s])
                }
            }
            _ => {
                // Default: bisect the longer board axis cleanly in half (Primary on low side).
                if bw >= bh {
                    (
                        MoatOrientation::Vertical,
                        0.5 * (bb.min[0] + bb.max[0]),
                        [1.0, 0.0],
                    )
                } else {
                    (
                        MoatOrientation::Horizontal,
                        0.5 * (bb.min[1] + bb.max[1]),
                        [0.0, 1.0],
                    )
                }
            }
        }
    };

    let (span_min_mm, span_max_mm, moat_min_mm, moat_max_mm) = match orientation {
        MoatOrientation::Vertical => (
            bb.min[1],
            bb.max[1],
            [split_mm - half_w, bb.min[1]],
            [split_mm + half_w, bb.max[1]],
        ),
        MoatOrientation::Horizontal => (
            bb.min[0],
            bb.max[0],
            [bb.min[0], split_mm - half_w],
            [bb.max[0], split_mm + half_w],
        ),
    };

    Some(MoatBoundary {
        index,
        primary_domain: dom_a,
        isolated_domain: dom_b,
        orientation,
        split_mm,
        normal,
        width_nm,
        span_min_mm,
        span_max_mm,
        moat_min_mm,
        moat_max_mm,
        barrier_instances,
    })
}

fn weighted_anchor(pts: &[(Point, bool)]) -> Option<Point> {
    if pts.is_empty() {
        return None;
    }
    let locked_only: Vec<Point> = pts
        .iter()
        .filter_map(|&(p, locked)| locked.then_some(p))
        .collect();
    if !locked_only.is_empty() {
        return Some(centroid(&locked_only));
    }
    let all: Vec<Point> = pts.iter().map(|&(p, _)| p).collect();
    Some(centroid(&all))
}

#[allow(clippy::too_many_arguments)]
fn choose_clean_split(
    default_mid: f64,
    lo_bound: f64,
    hi_bound: f64,
    pri_pts: &[(Point, bool)],
    iso_pts: &[(Point, bool)],
    axis: usize,
    normal_sign: f64,
    half_w: f64,
) -> f64 {
    if lo_bound >= hi_bound {
        return default_mid;
    }
    // Check if locked points constrain the feasible split interval.
    let mut min_feasible = lo_bound;
    let mut max_feasible = hi_bound;
    for &(p, locked) in pri_pts {
        if !locked {
            continue;
        }
        let v = p[axis];
        if normal_sign > 0.0 {
            min_feasible = min_feasible.max(v + half_w + 0.5);
        } else {
            max_feasible = max_feasible.min(v - half_w - 0.5);
        }
    }
    for &(p, locked) in iso_pts {
        if !locked {
            continue;
        }
        let v = p[axis];
        if normal_sign > 0.0 {
            max_feasible = max_feasible.min(v - half_w - 0.5);
        } else {
            min_feasible = min_feasible.max(v + half_w + 0.5);
        }
    }
    if min_feasible <= max_feasible {
        default_mid.clamp(min_feasible, max_feasible)
    } else {
        default_mid.clamp(lo_bound, hi_bound)
    }
}

/// Synthesize provenance-tracked all-layers copper keepout moat polygons along
/// every boundary in `plan`.
///
/// - On non-barrier spans: `KeepoutLayers::All`, `forbid: { fills: true, tracks: true, vias: true, pads: true }`.
/// - Under verified straddling barrier bridge spans: `KeepoutLayers::All`,
///   `forbid: { fills: true, tracks: true, vias: true, pads: false }` — breaking
///   only pad-courtyard rejection under valid barriers while continuously
///   forbidding tracks, vias, and copper fills across ALL copper layers!
pub fn synthesize_isolation_moats(
    project: &Project,
    plan: &IsolationPlan,
) -> Result<Vec<KeepoutSpec>> {
    let mut specs: Vec<KeepoutSpec> = Vec::new();
    for boundary in &plan.boundaries {
        // Collect tangent intervals occupied by valid placed barrier bridge bodies.
        let mut bridge_spans: Vec<(f64, f64, String)> = Vec::new();
        for &inst_id in &boundary.barrier_instances {
            let Some(IsolationComponentRole::BarrierBridge(bridge)) =
                plan.component_roles.get(&inst_id)
            else {
                continue;
            };
            let Some(fp) = LocalPartFootprint::of(project, inst_id) else {
                continue;
            };
            let Some(pl) = project.placement_of(inst_id) else {
                continue;
            };
            let tr =
                LocalPartFootprint::pose_transform(pl.position_mm(), pl.rotation_mdeg, pl.layer);
            let mut t_min = f64::INFINITY;
            let mut t_max = f64::NEG_INFINITY;
            for (_, ring) in &fp.courtyards {
                for &pt in ring {
                    let wpt = tr.apply(pt);
                    let t = boundary.tangent_coord(wpt);
                    t_min = t_min.min(t);
                    t_max = t_max.max(t);
                }
            }
            if t_min.is_finite() && t_max > t_min {
                let s0 = t_min.clamp(boundary.span_min_mm, boundary.span_max_mm);
                let s1 = t_max.clamp(boundary.span_min_mm, boundary.span_max_mm);
                if s1 - s0 > 0.05 {
                    bridge_spans.push((s0, s1, bridge.designator.clone()));
                }
            }
        }
        bridge_spans.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

        // Merge overlapping bridge spans.
        let mut merged_bridges: Vec<(f64, f64, String)> = Vec::new();
        for (s0, s1, name) in bridge_spans {
            if let Some(last) = merged_bridges.last_mut()
                && s0 <= last.1 + 0.05
            {
                last.1 = last.1.max(s1);
                last.2.push('_');
                last.2.push_str(&name);
            } else {
                merged_bridges.push((s0, s1, name));
            }
        }

        let half_w = boundary.half_width_mm();
        let make_strip_outline = |s0: f64, s1: f64| -> Result<Outline> {
            let (min_pt, max_pt) = match boundary.orientation {
                MoatOrientation::Vertical => (
                    [boundary.split_mm - half_w, s0],
                    [boundary.split_mm + half_w, s1],
                ),
                MoatOrientation::Horizontal => (
                    [s0, boundary.split_mm - half_w],
                    [s1, boundary.split_mm + half_w],
                ),
            };
            rect_outline_mm(min_pt, max_pt)
        };

        let mut cursor = boundary.span_min_mm;
        let mut seg_idx = 0usize;
        for (b0, b1, bname) in &merged_bridges {
            if *b0 - cursor > 0.05 {
                specs.push(KeepoutSpec {
                    name: format!("{ISOLATION_MOAT_PREFIX}{}_seg_{seg_idx}", boundary.index),
                    outline: make_strip_outline(cursor, *b0)?,
                    layers: KeepoutLayers::All,
                    forbid: KeepoutRules {
                        fills: true,
                        tracks: true,
                        vias: true,
                        pads: true,
                    },
                });
                seg_idx += 1;
            }
            // Under valid barrier bridge: forbid ALL copper tracks, vias, and
            // fills on ALL layers while letting the insulating barrier body straddle.
            specs.push(KeepoutSpec {
                name: format!("{ISOLATION_MOAT_PREFIX}{}_bridge_{bname}", boundary.index),
                outline: make_strip_outline(*b0, *b1)?,
                layers: KeepoutLayers::All,
                forbid: KeepoutRules {
                    fills: true,
                    tracks: true,
                    vias: true,
                    pads: false,
                },
            });
            cursor = *b1;
        }
        if boundary.span_max_mm - cursor > 0.05 {
            specs.push(KeepoutSpec {
                name: format!("{ISOLATION_MOAT_PREFIX}{}_seg_{seg_idx}", boundary.index),
                outline: make_strip_outline(cursor, boundary.span_max_mm)?,
                layers: KeepoutLayers::All,
                forbid: KeepoutRules {
                    fills: true,
                    tracks: true,
                    vias: true,
                    pads: true,
                },
            });
        }
    }
    Ok(specs)
}

/// Idempotently install synthesized all-layers isolation moat keepouts onto
/// `project`, replacing any previous `sparksmith:isolation_moat:` keepouts.
pub fn apply_isolation_moats(project: &mut Project, plan: &IsolationPlan) -> Result<Vec<Id>> {
    let specs = synthesize_isolation_moats(project, plan)?;
    let stale: Vec<Id> = project
        .keepouts
        .iter()
        .filter(|k| k.name.starts_with(ISOLATION_MOAT_PREFIX))
        .map(|k| k.id)
        .collect();
    for id in stale {
        let _ = fill::apply(project, FillCommand::DeleteKeepout { id });
    }
    let mut added = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(id) = fill::apply(
            project,
            FillCommand::AddKeepout {
                keepout: Box::new(spec),
            },
        )? {
            added.push(id);
        }
    }
    Ok(added)
}

/// Compute barrier-straddling moves, non-barrier domain separation moves, and
/// all-layers moat keepouts for all UNLOCKED components. Locked parts are NEVER
/// moved (`0 nm / 0 mdeg`).
pub fn plan_isolation_layout(
    project: &Project,
    plan: &IsolationPlan,
) -> Result<IsolationLayoutPlan> {
    let mut out = IsolationLayoutPlan::default();
    if !plan.has_isolation() {
        return Ok(out);
    }

    let board = project.board();
    let bb = board.bounds();

    // 1. Place unlocked barrier bridge components straddling their boundary line
    //    perpendicularly with primary pads strictly on Primary side and isolated
    //    pads strictly on Isolated side.
    for boundary in &plan.boundaries {
        let mut unlocked_barriers: Vec<(Id, &BarrierBridge)> = boundary
            .barrier_instances
            .iter()
            .filter(|&&id| !is_placement_locked(project, id))
            .filter_map(|&id| match plan.component_roles.get(&id) {
                Some(IsolationComponentRole::BarrierBridge(b)) => Some((id, b)),
                _ => None,
            })
            .collect();
        unlocked_barriers.sort_by_key(|&(id, _)| id);

        let count = unlocked_barriers.len();
        let usable_span = (boundary.span_max_mm - boundary.span_min_mm - 4.0).max(2.0);
        for (slot_i, (inst_id, bridge)) in unlocked_barriers.into_iter().enumerate() {
            let side = project
                .placement_of(inst_id)
                .map_or(Layer::Top, |p| p.layer);
            let rot_deg = choose_straddle_rotation_deg(bridge, boundary, side);
            let rot_angle = Angle::from_degrees_f64_rounded(rot_deg)?;

            // Compute rotated local midpoint offset so the barrier's pad gap
            // midpoint lands exactly on the moat centerline!
            let tr0 = LocalPartFootprint::pose_transform([0.0, 0.0], rot_angle, side);
            let mid_offset = tr0.apply(bridge.pad_midpoint_local_mm);

            let desired_t = project
                .placement_of(inst_id)
                .map(|p| boundary.tangent_coord(p.position_mm()))
                .unwrap_or_else(|| {
                    boundary.span_min_mm
                        + 2.0
                        + usable_span * (slot_i as f64 + 0.5) / (count as f64)
                });
            // Spread multiple barriers deterministically along the moat if they
            // would otherwise overlap on the tangent axis.
            let target_t = if count > 1 {
                boundary.span_min_mm + 2.0 + usable_span * (slot_i as f64 + 0.5) / (count as f64)
            } else {
                desired_t.clamp(boundary.span_min_mm + 2.5, boundary.span_max_mm - 2.5)
            };
            let center_on_line = boundary.centerline_point(target_t);
            let target_pos = [
                center_on_line[0] - mid_offset[0],
                center_on_line[1] - mid_offset[1],
            ];
            out.barrier_moves.push(PartMove {
                instance: inst_id,
                position: target_pos,
                rotation_deg: rot_deg,
                layer: side,
            });
        }
    }

    // 2. Push any UNLOCKED single-domain component whose courtyard/pads cross
    //    or lie on the wrong side of any boundary cleanly onto its domain's side.
    for (&inst_id, role) in &plan.component_roles {
        if is_placement_locked(project, inst_id) {
            continue;
        }
        let IsolationComponentRole::SingleDomain { domain } = role else {
            continue;
        };
        if !domain.is_assigned() {
            continue;
        }
        let Some(pl) = project.placement_of(inst_id) else {
            continue;
        };
        let Some(fp) = LocalPartFootprint::of(project, inst_id) else {
            continue;
        };
        let mut pos = pl.position_mm();
        let rot = pl.rotation_mdeg;
        let side = pl.layer;
        let mut moved = false;

        for boundary in &plan.boundaries {
            if *domain != boundary.primary_domain && *domain != boundary.isolated_domain {
                continue;
            }
            let want_positive = *domain == boundary.isolated_domain;
            let tr = LocalPartFootprint::pose_transform(pos, rot, side);
            let (d_min, d_max) = footprint_signed_extent(&fp, &tr, boundary);
            let margin = boundary.half_width_mm() + 0.5;
            let shift = if want_positive {
                if d_min < margin { margin - d_min } else { 0.0 }
            } else if d_max > -margin {
                -margin - d_max
            } else {
                0.0
            };
            if shift.abs() > 1e-4 {
                pos[0] += boundary.normal[0] * shift;
                pos[1] += boundary.normal[1] * shift;
                // Keep inside board outline with basic margin.
                pos[0] = pos[0].clamp(bb.min[0] + 1.5, bb.max[0] - 1.5);
                pos[1] = pos[1].clamp(bb.min[1] + 1.5, bb.max[1] - 1.5);
                moved = true;
            }
        }
        if moved {
            out.domain_moves.push(PartMove {
                instance: inst_id,
                position: pos,
                rotation_deg: rot.to_degrees_f64(),
                layer: side,
            });
        }
    }

    // Build synthesized keepouts against a preview project with barrier moves applied
    // so bridge spans reflect the final straddled positions.
    let mut preview = project.clone();
    for mv in &out.barrier_moves {
        if let Some(p) = preview
            .placements
            .iter_mut()
            .find(|p| p.instance == mv.instance)
            && let Ok(pt_nm) = PointNm::from_mm_f64_rounded(mv.position)
        {
            p.position = pt_nm;
            p.rotation_mdeg = Angle::from_degrees_f64_rounded(mv.rotation_deg)?;
            p.layer = mv.layer;
        }
    }
    out.keepouts = synthesize_isolation_moats(&preview, plan)?;
    Ok(out)
}

/// Pick the quarter-turn rotation (`0`, `90`, `180`, `270`) aligning `bridge`'s
/// `primary -> isolated` local pad axis with `boundary.normal`.
fn choose_straddle_rotation_deg(
    bridge: &BarrierBridge,
    boundary: &MoatBoundary,
    side: Layer,
) -> f64 {
    let mut target_normal = boundary.normal;
    if bridge.primary_domain != boundary.primary_domain {
        target_normal = [-target_normal[0], -target_normal[1]];
    }
    let mut best_deg = 0.0;
    let mut best_dot = f64::NEG_INFINITY;
    for deg in [0.0, 90.0, 180.0, 270.0] {
        let Ok(ang) = Angle::from_degrees_f64_rounded(deg) else {
            continue;
        };
        let tr = LocalPartFootprint::pose_transform([0.0, 0.0], ang, side);
        let p0 = tr.apply([0.0, 0.0]);
        let p1 = tr.apply(bridge.bridge_axis_local);
        let v = [p1[0] - p0[0], p1[1] - p0[1]];
        let d = v[0] * target_normal[0] + v[1] * target_normal[1];
        if d > best_dot {
            best_dot = d;
            best_deg = deg;
        }
    }
    best_deg
}

/// Hard placement & layout verifier rejecting ANY non-barrier part, trace, via,
/// or copper fill straddling or crossing an isolation moat, and verifying that
/// every barrier bridge strictly straddles with primary/isolated pads on their
/// respective sides.
pub fn verify_isolation(project: &Project, plan: &IsolationPlan) -> IsolationVerificationReport {
    let mut report = IsolationVerificationReport::default();
    report
        .violations
        .extend(plan.structural_shorts.iter().cloned());

    // 1. Check all components (unverified mixed, non-barrier domain separation,
    //    and barrier straddling).
    for (&inst_id, role) in &plan.component_roles {
        match role {
            IsolationComponentRole::UnverifiedMixedDomain { reason, .. } => {
                let desig = project
                    .instance(inst_id)
                    .map_or_else(|| format!("#{inst_id}"), |i| i.designator.clone());
                report
                    .violations
                    .push(IsolationViolation::UnverifiedMixedComponent {
                        instance: inst_id,
                        designator: desig,
                        reason: reason.clone(),
                    });
            }
            IsolationComponentRole::BarrierBridge(bridge) => {
                report.checked_barriers += 1;
                if !bridge.creepage_sufficient {
                    report
                        .violations
                        .push(IsolationViolation::InsufficientPackageCreepage {
                            instance: inst_id,
                            designator: bridge.designator.clone(),
                            pad_gap_mm: bridge.package_pad_gap_mm,
                            required_mm: bridge.required_clearance_nm.to_mm_f64(),
                        });
                }
                let Some(pl) = project.placement_of(inst_id) else {
                    continue;
                };
                let tr = LocalPartFootprint::pose_transform(
                    pl.position_mm(),
                    pl.rotation_mdeg,
                    pl.layer,
                );
                for boundary in &plan.boundaries {
                    let matches_pair = (bridge.primary_domain == boundary.primary_domain
                        && bridge.isolated_domain == boundary.isolated_domain)
                        || (bridge.primary_domain == boundary.isolated_domain
                            && bridge.isolated_domain == boundary.primary_domain);
                    if !matches_pair {
                        continue;
                    }
                    let pri_is_neg = bridge.primary_domain == boundary.primary_domain;
                    let half_w = boundary.half_width_mm();

                    // Check every primary pad is strictly on the Primary side outside the moat,
                    // and every isolated pad is strictly on the Isolated side outside the moat.
                    let mut pri_ok = true;
                    let mut iso_ok = true;
                    let mut pri_inside_moat = false;
                    let mut iso_inside_moat = false;
                    for &pt in &bridge.primary_group.local_pads_mm {
                        let d = boundary.signed_distance_mm(tr.apply(pt));
                        if d.abs() < half_w - ISO_EPS_MM {
                            pri_inside_moat = true;
                        }
                        if pri_is_neg {
                            if d > -half_w + ISO_EPS_MM {
                                pri_ok = false;
                            }
                        } else if d < half_w - ISO_EPS_MM {
                            pri_ok = false;
                        }
                    }
                    for &pt in &bridge.isolated_group.local_pads_mm {
                        let d = boundary.signed_distance_mm(tr.apply(pt));
                        if d.abs() < half_w - ISO_EPS_MM {
                            iso_inside_moat = true;
                        }
                        if pri_is_neg {
                            if d < half_w - ISO_EPS_MM {
                                iso_ok = false;
                            }
                        } else if d > -half_w + ISO_EPS_MM {
                            iso_ok = false;
                        }
                    }

                    if pri_inside_moat || iso_inside_moat {
                        report
                            .violations
                            .push(IsolationViolation::BarrierPadsInsideMoat {
                                instance: inst_id,
                                designator: bridge.designator.clone(),
                                boundary_index: boundary.index,
                                detail: format!(
                                    "barrier {} has pads inside isolation moat {}",
                                    bridge.designator, boundary.index
                                ),
                            });
                    } else if !pri_ok || !iso_ok {
                        report.violations.push(IsolationViolation::BarrierDoesNotStraddle {
                            instance: inst_id,
                            designator: bridge.designator.clone(),
                            boundary_index: boundary.index,
                            detail: format!(
                                "barrier {} does not straddle moat {} with primary/isolated pads on opposite sides",
                                bridge.designator, boundary.index
                            ),
                        });
                    }
                }
            }
            IsolationComponentRole::SingleDomain { domain } => {
                let Some(pl) = project.placement_of(inst_id) else {
                    continue;
                };
                let Some(fp) = LocalPartFootprint::of(project, inst_id) else {
                    continue;
                };
                report.checked_components += 1;
                let desig = project
                    .instance(inst_id)
                    .map_or_else(|| format!("#{inst_id}"), |i| i.designator.clone());
                let tr = LocalPartFootprint::pose_transform(
                    pl.position_mm(),
                    pl.rotation_mdeg,
                    pl.layer,
                );
                for boundary in &plan.boundaries {
                    let (d_min, d_max) = footprint_signed_extent(&fp, &tr, boundary);
                    let half_w = boundary.half_width_mm();
                    // Any non-barrier part overlapping the moat strip fails.
                    if d_max > -half_w + ISO_EPS_MM && d_min < half_w - ISO_EPS_MM {
                        report
                            .violations
                            .push(IsolationViolation::NonBarrierCrossesMoat {
                                instance: inst_id,
                                designator: desig.clone(),
                                domain: *domain,
                                boundary_index: boundary.index,
                            });
                        continue;
                    }
                    // Domain-assigned single-domain parts must stay on their assigned side.
                    if *domain == boundary.primary_domain && d_max > -half_w + ISO_EPS_MM {
                        report
                            .violations
                            .push(IsolationViolation::NonBarrierWrongSide {
                                instance: inst_id,
                                designator: desig.clone(),
                                domain: *domain,
                                boundary_index: boundary.index,
                                signed_distance_mm: d_max,
                            });
                    } else if *domain == boundary.isolated_domain && d_min < half_w - ISO_EPS_MM {
                        report
                            .violations
                            .push(IsolationViolation::NonBarrierWrongSide {
                                instance: inst_id,
                                designator: desig.clone(),
                                domain: *domain,
                                boundary_index: boundary.index,
                                signed_distance_mm: d_min,
                            });
                    }
                }
            }
        }
    }

    // 2. Reject ANY copper track on ANY layer crossing or entering a moat!
    for track in &project.tracks {
        report.checked_tracks += 1;
        let a = track.start.to_mm_f64();
        let b = track.end.to_mm_f64();
        let half_tw = track.width_nm.to_mm_f64() * 0.5;
        for boundary in &plan.boundaries {
            if segment_hits_moat(a, b, half_tw, boundary) {
                report
                    .violations
                    .push(IsolationViolation::TrackCrossesMoat {
                        track_id: track.id,
                        net_id: track.net,
                        boundary_index: boundary.index,
                    });
            }
        }
    }

    // 3. Reject ANY via encroaching into a moat!
    for via in &project.vias {
        report.checked_vias += 1;
        let at = via.position_mm();
        let r = via.diameter_nm.to_mm_f64() * 0.5;
        for boundary in &plan.boundaries {
            if circle_hits_moat(at, r, boundary) {
                report.violations.push(IsolationViolation::ViaInsideMoat {
                    via_id: via.id,
                    net_id: via.net,
                    boundary_index: boundary.index,
                });
            }
        }
    }

    // 4. Reject ANY copper fill (computed copper or authored outline if uncomputed)
    //    overlapping a moat!
    for fill in &project.fills {
        report.checked_fills += 1;
        for boundary in &plan.boundaries {
            let mut hits = false;
            if let Some(computed) = &fill.computed {
                for region in &computed.regions {
                    let ring: Vec<Point> = region.outer.iter().map(|p| p.to_mm_f64()).collect();
                    if polygon_hits_moat(&ring, boundary) {
                        hits = true;
                        break;
                    }
                }
            } else {
                let ring = flatten_outline(&fill.outline);
                if polygon_hits_moat(&ring, boundary) {
                    hits = true;
                }
            }
            if hits {
                report.violations.push(IsolationViolation::FillCrossesMoat {
                    fill_id: fill.id,
                    net_id: fill.net.unwrap_or(0),
                    boundary_index: boundary.index,
                });
            }
        }
    }

    report.passed = report.violations.is_empty();
    report
}

/// Placement energy term penalizing moat violations and non-straddling barriers
/// inside `pose_solver.rs`.
pub(crate) fn isolation_pose_energy(
    plan: &IsolationPlan,
    poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
) -> f64 {
    if !plan.has_isolation() {
        return 0.0;
    }
    let mut energy = 0.0;
    for (&inst_id, role) in &plan.component_roles {
        let (Some(&pose), Some(fp)) = (poses.get(&inst_id), footprints.get(&inst_id)) else {
            continue;
        };
        let tr =
            LocalPartFootprint::pose_transform(pose.position.to_mm_f64(), pose.rotation, pose.side);
        match role {
            IsolationComponentRole::SingleDomain { domain } => {
                for boundary in &plan.boundaries {
                    let (d_min, d_max) = footprint_signed_extent(fp, &tr, boundary);
                    let half_w = boundary.half_width_mm();
                    if *domain == boundary.primary_domain {
                        let excess = (d_max + half_w).max(0.0);
                        if excess > 0.0 {
                            energy += 2000.0 + 500.0 * excess;
                        }
                    } else if *domain == boundary.isolated_domain {
                        let excess = (half_w - d_min).max(0.0);
                        if excess > 0.0 {
                            energy += 2000.0 + 500.0 * excess;
                        }
                    } else if d_max > -half_w && d_min < half_w {
                        // Unassigned non-barrier overlapping moat.
                        let pen = (d_max + half_w).min(half_w - d_min).max(0.0);
                        energy += 1500.0 + 400.0 * pen;
                    }
                }
            }
            IsolationComponentRole::BarrierBridge(bridge) => {
                for boundary in &plan.boundaries {
                    let matches_pair = (bridge.primary_domain == boundary.primary_domain
                        && bridge.isolated_domain == boundary.isolated_domain)
                        || (bridge.primary_domain == boundary.isolated_domain
                            && bridge.isolated_domain == boundary.primary_domain);
                    if !matches_pair {
                        continue;
                    }
                    let pri_is_neg = bridge.primary_domain == boundary.primary_domain;
                    let half_w = boundary.half_width_mm();
                    // Penalize primary or isolated pads crossing onto the wrong side or into moat.
                    for &pt in &bridge.primary_group.local_pads_mm {
                        let d = boundary.signed_distance_mm(tr.apply(pt));
                        let excess = if pri_is_neg {
                            (d + half_w).max(0.0)
                        } else {
                            (half_w - d).max(0.0)
                        };
                        if excess > 0.0 {
                            energy += 1500.0 + 500.0 * excess;
                        }
                    }
                    for &pt in &bridge.isolated_group.local_pads_mm {
                        let d = boundary.signed_distance_mm(tr.apply(pt));
                        let excess = if pri_is_neg {
                            (half_w - d).max(0.0)
                        } else {
                            (d + half_w).max(0.0)
                        };
                        if excess > 0.0 {
                            energy += 1500.0 + 500.0 * excess;
                        }
                    }
                    // Gentle centering pull keeping pad midpoint aligned to moat centerline.
                    let mid_d = boundary.signed_distance_mm(tr.apply(bridge.pad_midpoint_local_mm));
                    energy += 50.0 * mid_d.abs();
                }
            }
            IsolationComponentRole::UnverifiedMixedDomain { .. } => {}
        }
    }
    energy
}

// ---------------------------------------------------------------------------
// Internal geometry helpers
// ---------------------------------------------------------------------------

fn footprint_signed_extent(
    fp: &LocalPartFootprint,
    tr: &Transform2,
    boundary: &MoatBoundary,
) -> (f64, f64) {
    let mut d_min = f64::INFINITY;
    let mut d_max = f64::NEG_INFINITY;
    for (_, ring) in &fp.courtyards {
        for &p in ring {
            let d = boundary.signed_distance_mm(tr.apply(p));
            d_min = d_min.min(d);
            d_max = d_max.max(d);
        }
    }
    for (_, ring) in &fp.pads {
        for &p in ring {
            let d = boundary.signed_distance_mm(tr.apply(p));
            d_min = d_min.min(d);
            d_max = d_max.max(d);
        }
    }
    if !d_min.is_finite() {
        let c = boundary.signed_distance_mm(tr.apply([0.0, 0.0]));
        (c, c)
    } else {
        (d_min, d_max)
    }
}

fn segment_hits_moat(a: Point, b: Point, half_width: f64, boundary: &MoatBoundary) -> bool {
    let expanded = boundary.bounds().inflated(half_width - ISO_EPS_MM);
    let seg_bounds = Bounds {
        min: [a[0].min(b[0]), a[1].min(b[1])],
        max: [a[0].max(b[0]), a[1].max(b[1])],
    };
    if !seg_bounds.intersects(&expanded) {
        return false;
    }
    let poly = boundary.polygon();
    if polygon_contains(&poly, a) || polygon_contains(&poly, b) {
        return true;
    }
    polyline_polygon_distance(&[a, b], &poly) < half_width - ISO_EPS_MM
}

fn circle_hits_moat(center: Point, radius: f64, boundary: &MoatBoundary) -> bool {
    let poly = boundary.polygon();
    if polygon_contains(&poly, center) {
        return true;
    }
    polyline_polygon_distance(&[center, center], &poly) < radius - ISO_EPS_MM
}

fn polygon_hits_moat(ring: &[Point], boundary: &MoatBoundary) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let Some(rb) = Bounds::of(ring.iter().copied()) else {
        return false;
    };
    let mb = boundary.bounds();
    if !rb.intersects(&mb) {
        return false;
    }
    let mpoly = boundary.polygon();
    polygons_overlap(ring, &mpoly)
}

fn flatten_outline(outline: &Outline) -> Vec<Point> {
    flatten(outline, ISO_FLATTEN_MM)
}

fn rect_outline_mm(min_mm: [f64; 2], max_mm: [f64; 2]) -> Result<Outline> {
    if max_mm[0] <= min_mm[0] || max_mm[1] <= min_mm[1] {
        return Err(Error::Invalid(
            "isolation_moat: degenerate keepout rectangle".into(),
        ));
    }
    let p0 = PointNm::from_mm_f64_rounded([min_mm[0], min_mm[1]])?;
    let p1 = PointNm::from_mm_f64_rounded([max_mm[0], min_mm[1]])?;
    let p2 = PointNm::from_mm_f64_rounded([max_mm[0], max_mm[1]])?;
    let p3 = PointNm::from_mm_f64_rounded([min_mm[0], max_mm[1]])?;
    Ok(Outline {
        start: p0,
        segments: vec![
            Segment::Line { to: p1 },
            Segment::Line { to: p2 },
            Segment::Line { to: p3 },
            Segment::Line { to: p0 },
        ],
    })
}

fn centroid(pts: &[Point]) -> Point {
    if pts.is_empty() {
        return [0.0, 0.0];
    }
    let n = pts.len() as f64;
    let sx: f64 = pts.iter().map(|p| p[0]).sum();
    let sy: f64 = pts.iter().map(|p| p[1]).sum();
    [sx / n, sy / n]
}

fn ring_to_ring_distance(a: &[Point], b: &[Point]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return f64::INFINITY;
    }
    if polygons_overlap(a, b) {
        return 0.0;
    }
    let mut best = f64::INFINITY;
    for i in 0..a.len() {
        let a0 = a[i];
        let a1 = a[(i + 1) % a.len()];
        for j in 0..b.len() {
            let b0 = b[j];
            let b1 = b[(j + 1) % b.len()];
            best = best
                .min(segment_distance(a0, b0, b1))
                .min(segment_distance(b0, a0, a1))
                .min(distance(a0, b0));
        }
    }
    best
}

fn placement_world_transform(project: &Project, instance: Id) -> Option<Transform2> {
    let pl = project.placement_of(instance)?;
    let inst = project.instance(instance)?;
    let phys = instances::resolve(&project.library, inst).ok()?.physical?;
    Some(placement_transform(pl, &phys.footprint.definition.datum))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{DefinitionId, Endpoint, PackageTerminalId, PadId};
    use crate::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, ShapeNm, Side};
    use crate::library::{PackageTerminal, Terminal, TerminalClass, TerminalMap};
    use crate::model::{CopperLayer, Net, Placement, Track, Via};
    use crate::rules::{ClassClearance, NetClass, NetClassAssignment, NetClassSpec};

    /// Build a synthetic isolated power + data board by cloning `Engine::demo()`
    /// library templates into distinct components:
    /// - Primary MCU (`U_PRI`, locked on left) & Isolated load (`U_ISO`, locked on right)
    /// - 8-pin wide-body digital isolator (`U6`, ISO7741-style, 6.2 mm pad gap)
    /// - 6-pin isolated transformer driver (`U10`, SN6501-style, 6.2 mm pad gap)
    /// - Explicit `ClassClearance { isolation: true, nm: 4.0 mm }` between `PRIMARY` & `ISOLATED`
    fn make_isolated_board() -> std::result::Result<Project, Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        proj.tracks.clear();
        proj.vias.clear();
        proj.fills.clear();
        proj.keepouts.clear();
        proj.wires.clear();

        let base_inst = proj.instances.first().cloned().ok_or("demo instance")?;
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let tpl_pad = tpl_fp.definition.pads.first().cloned().ok_or("demo pad")?;

        let mut register_part = |tag: u64,
                                 name: &str,
                                 pad_specs: &[(u32, f64, f64)],
                                 body_w: f64,
                                 body_h: f64|
         -> std::result::Result<
            (DefinitionId, DefinitionId, DefinitionId),
            Box<dyn std::error::Error>,
        > {
            let comp_id = DefinitionId(9000 + tag);
            let pkg_id = DefinitionId(9100 + tag);
            let fp_id = DefinitionId(9200 + tag);
            let bind_id = DefinitionId(9300 + tag);

            let mut comp = tpl_comp.clone();
            comp.id = comp_id;
            comp.meta.name = name.into();
            comp.definition.implementations = vec![crate::ids::BindingRef {
                id: bind_id,
                revision: tpl_bind.revision,
            }];
            comp.definition.terminals = pad_specs
                .iter()
                .map(|&(idx, _, _)| Terminal {
                    id: TerminalId(idx),
                    name: format!("P{idx}"),
                    class: TerminalClass::Electrical(Default::default()),
                    note: None,
                })
                .collect();
            proj.library.components.push(comp);

            let mut pkg = tpl_pkg.clone();
            pkg.id = pkg_id;
            pkg.meta.name = format!("{name}_pkg");
            pkg.definition.terminals = pad_specs
                .iter()
                .map(|&(idx, _, _)| PackageTerminal {
                    id: PackageTerminalId(idx),
                    designation: format!("{idx}"),
                })
                .collect();
            proj.library.packages.push(pkg);

            let mut fp = tpl_fp.clone();
            fp.id = fp_id;
            fp.meta.name = format!("{name}_fp");
            fp.definition.package.id = pkg_id;
            fp.definition.pads = pad_specs
                .iter()
                .map(|&(idx, x, y)| {
                    let mut p = tpl_pad.clone();
                    p.id = PadId(idx);
                    p.number = format!("{idx}");
                    p.terminal = Some(PackageTerminalId(idx));
                    p.position = PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
                    p
                })
                .collect();
            let cy_shape = ShapeNm::Rect {
                a: PointNm::from_mm_f64_rounded([-body_w * 0.5, -body_h * 0.5])?,
                b: PointNm::from_mm_f64_rounded([body_w * 0.5, body_h * 0.5])?,
                radius_nm: Nm::ZERO,
            };
            fp.definition.graphics = vec![FootprintGraphic {
                id: crate::ids::GraphicId(1),
                layer: DrawingLayer::Courtyard,
                side: Side::Component,
                item: Item::Shape {
                    shape: cy_shape,
                    width_nm: Nm::from_mm_f64_rounded(0.05)?,
                    fill: Fill::None,
                },
            }];
            proj.library.footprints.push(fp);

            let mut bind = tpl_bind.clone();
            bind.id = bind_id;
            bind.meta.name = format!("{name}_bind");
            bind.definition.component = comp_id;
            bind.definition.package.id = pkg_id;
            bind.definition.footprints = vec![crate::ids::FootprintRef {
                id: fp_id,
                revision: tpl_fp.revision,
            }];
            bind.definition.mappings = pad_specs
                .iter()
                .map(|&(idx, _, _)| TerminalMap {
                    package_terminal: PackageTerminalId(idx),
                    terminal: TerminalId(idx),
                    pin_delay: None,
                })
                .collect();
            proj.library.bindings.push(bind);

            Ok((comp_id, fp_id, bind_id))
        };

        // Wide-body isolator footprint: Primary pins at x = -3.8 mm, Isolated pins at x = +3.8 mm
        let iso_data_pads = vec![
            (1, -3.8, -1.905),
            (2, -3.8, -0.635),
            (3, -3.8, 0.635),
            (4, -3.8, 1.905),
            (5, 3.8, 1.905),
            (6, 3.8, 0.635),
            (7, 3.8, -0.635),
            (8, 3.8, -1.905),
        ];
        let iso_pwr_pads = vec![
            (1, -3.8, -1.27),
            (2, -3.8, 0.0),
            (3, -3.8, 1.27),
            (4, 3.8, 1.27),
            (5, 3.8, 0.0),
            (6, 3.8, -1.27),
        ];
        let small_ic_pads = vec![
            (1, -1.5, -0.8),
            (2, -1.5, 0.8),
            (3, 1.5, 0.8),
            (4, 1.5, -0.8),
        ];

        let (c_data, f_data, b_data) =
            register_part(1, "DigitalIsolator", &iso_data_pads, 9.2, 5.4)?;
        let (c_pwr, f_pwr, b_pwr) = register_part(2, "IsolatedDriver", &iso_pwr_pads, 9.2, 4.4)?;
        let (c_pri, f_pri, b_pri) = register_part(3, "PrimaryMcu", &small_ic_pads, 4.2, 3.2)?;
        let (c_iso, f_iso, b_iso) = register_part(4, "IsolatedLoad", &small_ic_pads, 4.2, 3.2)?;

        let make_inst = |id: Id, desig: &str, c, f, b| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = desig.into();
            inst.component.id = c;
            inst.physical = Some(crate::model::PhysicalChoice {
                binding: b,
                footprint: f,
            });
            inst
        };

        proj.instances.clear();
        proj.instances.extend([
            make_inst(1001, "U_PRI", c_pri, f_pri, b_pri),
            make_inst(1002, "U_ISO", c_iso, f_iso, b_iso),
            make_inst(1003, "U6", c_data, f_data, b_data),
            make_inst(1004, "U10", c_pwr, f_pwr, b_pwr),
        ]);

        proj.placements.clear();
        proj.placements.extend([
            Placement {
                instance: 1001,
                position: PointNm::from_mm_f64_rounded([8.0, 15.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 1002,
                position: PointNm::from_mm_f64_rounded([42.0, 15.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 1003,
                position: PointNm::from_mm_f64_rounded([15.0, 10.0])?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(180.0)?,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 1004,
                position: PointNm::from_mm_f64_rounded([35.0, 20.0])?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(90.0)?,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ]);

        proj.nets.clear();
        proj.nets.extend([
            Net {
                id: 2001,
                name: "PRI_3V3".into(),
                terminals: vec![
                    Endpoint {
                        instance: 1001,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 1003,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 1004,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 2002,
                name: "PRI_TX".into(),
                terminals: vec![
                    Endpoint {
                        instance: 1001,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 1003,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 1004,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 2003,
                name: "ISO_5V".into(),
                terminals: vec![
                    Endpoint {
                        instance: 1002,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 1003,
                        terminal: TerminalId(5),
                    },
                    Endpoint {
                        instance: 1004,
                        terminal: TerminalId(4),
                    },
                ],
            },
            Net {
                id: 2004,
                name: "ISO_TX".into(),
                terminals: vec![
                    Endpoint {
                        instance: 1002,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 1003,
                        terminal: TerminalId(6),
                    },
                    Endpoint {
                        instance: 1004,
                        terminal: TerminalId(5),
                    },
                ],
            },
        ]);

        let pri_cls = NetClassId(501);
        let iso_cls = NetClassId(502);
        proj.rules.net_classes.push(NetClass::from_spec(
            pri_cls,
            NetClassSpec {
                name: "PRIMARY".into(),
                ..Default::default()
            },
        ));
        proj.rules.net_classes.push(NetClass::from_spec(
            iso_cls,
            NetClassSpec {
                name: "ISOLATED".into(),
                ..Default::default()
            },
        ));
        proj.rules.assignments = vec![
            NetClassAssignment {
                net: 2001,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 2002,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 2003,
                class: iso_cls,
            },
            NetClassAssignment {
                net: 2004,
                class: iso_cls,
            },
        ];
        proj.rules.class_clearances.push(ClassClearance {
            a: pri_cls,
            b: iso_cls,
            nm: Nm::from_mm_f64_rounded(4.0)?,
            isolation: true,
        });

        Ok(proj)
    }

    #[test]
    fn galvanic_isolation_detects_barriers_straddles_moat_and_rejects_crossings()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut proj = make_isolated_board()?;
        let original = proj.clone();

        let plan = analyze_isolation(&proj);
        assert!(plan.has_isolation());
        assert!(plan.structural_shorts.is_empty());
        assert_eq!(
            plan.domains_by_net.get(&2001),
            Some(&IsolationDomain::Primary)
        );
        assert_eq!(
            plan.domains_by_net.get(&2003),
            Some(&IsolationDomain::Isolated(1))
        );
        assert!(matches!(
            plan.component_roles.get(&1001),
            Some(IsolationComponentRole::SingleDomain {
                domain: IsolationDomain::Primary
            })
        ));
        assert!(matches!(
            plan.component_roles.get(&1002),
            Some(IsolationComponentRole::SingleDomain {
                domain: IsolationDomain::Isolated(1)
            })
        ));
        assert!(matches!(
            plan.component_roles.get(&1003),
            Some(IsolationComponentRole::BarrierBridge(b)) if b.creepage_sufficient
        ));
        assert!(matches!(
            plan.component_roles.get(&1004),
            Some(IsolationComponentRole::BarrierBridge(b)) if b.creepage_sufficient
        ));
        assert_eq!(plan.boundaries.len(), 1);

        let pre_verify = verify_isolation(&proj, &plan);
        assert!(
            !pre_verify.passed,
            "misplaced barriers must fail isolation verification"
        );

        let layout_plan = plan_isolation_layout(&proj, &plan)?;
        assert_eq!(layout_plan.barrier_moves.len(), 2);
        for mv in layout_plan
            .barrier_moves
            .iter()
            .chain(layout_plan.domain_moves.iter())
        {
            if let Some(p) = proj
                .placements
                .iter_mut()
                .find(|p| p.instance == mv.instance)
            {
                p.position = PointNm::from_mm_f64_rounded(mv.position)?;
                p.rotation_mdeg = Angle::from_degrees_f64_rounded(mv.rotation_deg)?;
                p.layer = mv.layer;
            }
        }
        let moat_ids = apply_isolation_moats(&mut proj, &plan)?;
        assert!(
            !moat_ids.is_empty(),
            "expected all-layers isolation moat keepouts"
        );
        assert!(
            proj.keepouts
                .iter()
                .filter(|k| k.name.starts_with(ISOLATION_MOAT_PREFIX))
                .all(|k| k.layers == KeepoutLayers::All
                    && k.forbid.tracks
                    && k.forbid.vias
                    && k.forbid.fills),
            "every moat keepout must forbid tracks, vias, and fills on ALL layers"
        );

        crate::plan::route_loop::assert_locked_poses_unchanged(&original, &proj)?;

        let post_verify = verify_isolation(&proj, &plan);
        assert!(
            post_verify.passed,
            "straddled barriers & separated domains should pass: {:?}",
            post_verify.violations
        );

        let split_x = plan.boundaries[0].split_mm;
        let mid_y = 0.5 * (plan.boundaries[0].span_min_mm + plan.boundaries[0].span_max_mm);
        let mut with_track = proj.clone();
        with_track.tracks.push(Track {
            id: 880_001,
            net: 2001,
            layer: CopperLayer::Inner(1),
            start: PointNm::from_mm_f64_rounded([split_x - 5.0, mid_y])?,
            end: PointNm::from_mm_f64_rounded([split_x + 5.0, mid_y])?,
            width_nm: Nm::from_mm_f64_rounded(0.25)?,
            arc: None,
            teardrop: Default::default(),
            locked: false,
        });
        let track_check = verify_isolation(&with_track, &plan);
        assert!(
            track_check.violations.iter().any(|v| matches!(
                v,
                IsolationViolation::TrackCrossesMoat {
                    track_id: 880_001,
                    ..
                }
            )),
            "inner-layer track crossing moat must be rejected"
        );

        let mut with_via = proj.clone();
        with_via.vias.push(Via {
            id: 880_002,
            net: 2001,
            position: PointNm::from_mm_f64_rounded([split_x, mid_y])?,
            diameter_nm: Nm::from_mm_f64_rounded(0.6)?,
            drill_nm: Nm::from_mm_f64_rounded(0.3)?,
            span: Default::default(),
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        let via_check = verify_isolation(&with_via, &plan);
        assert!(
            via_check.violations.iter().any(|v| matches!(
                v,
                IsolationViolation::ViaInsideMoat {
                    via_id: 880_002,
                    ..
                }
            )),
            "via inside moat must be rejected"
        );

        Ok(())
    }
}
