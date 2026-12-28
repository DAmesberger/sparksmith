//! Cross-board electrical continuity ([`CrossBoardNetGraph`]), intra-board Net
//! Ties, cross-board Net Bridges, ERC, 3D interconnect & port keepout collision
//! verification, and kinematic solver diagnostics for multi-board assemblies.
use crate::ffc::ResolvedFfc;
use crate::flex::validate_flex_board_with_stackup;
use crate::harness::ResolvedHarness;
use crate::interconnect::{
    ConnectorPins, ResolvedInterconnect, connector_pins_silent, resolve_all_interconnects,
};
use crate::interference::{
    FLUSH_TOL_MM, MechanicalSolidMesh, PreparedSolidMesh, derive_mating_plug_envelope,
    is_external_mating_port,
};
use crate::mates::{Aabb3, ResolvedAssembly};
use crate::mesh::{AssemblyConductorRef, add3, scale3};
use crate::model::{AssemblySpec, PortRef};
use crate::solver::{AcyclicTreeSolver, AssemblySolver};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::completeness;
use sparksmith_core::geometry::Point3;
use sparksmith_core::instances;
use sparksmith_core::instances::ties;
use sparksmith_core::interface::package::all_board_ports;
use sparksmith_core::layout;
use sparksmith_core::library::PackageModel;
use sparksmith_core::library::tie::JumperState;
use sparksmith_core::model::Project;
use std::collections::{BTreeMap, BTreeSet};

/// Default minimum 3D clearance between non-mated boards/bodies (mm).
pub const DEFAULT_MIN_CLEARANCE_MM: f64 = 0.50;

/// Severity of an assembly check finding.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Error,
    Warning,
}

/// One cross-board electrical or 3D mechanical finding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyFinding {
    pub code: String,
    pub severity: FindingSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interconnect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_mm: Option<Point3>,
}

/// Electrical domain inferred from a net name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum NetDomain {
    Ground,
    /// Power rail with known nominal voltage in millivolts (e.g. `3300` for 3V3).
    PowerMv(u32),
    /// Named power rail without an explicit numeric voltage (e.g. `VDD`, `VBAT`).
    PowerNamed(String),
    Signal,
}

/// One board's local net participating in a merged cross-board net.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct BoardNetMember {
    pub board_id: String,
    pub net_name: String,
    pub domain: NetDomain,
}

/// One intra-board closed Net Tie joining two nets on the same board.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct IntraBoardTieEdge {
    pub board_id: String,
    pub designator: String,
    pub net_a: String,
    pub net_b: String,
}

/// One resolved electrical net spanning one or more boards, intra-board closed
/// Net Ties, inter-board conductors, and explicit cross-board Net Bridges.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrossBoardNet {
    pub canonical_name: String,
    pub members: Vec<BoardNetMember>,
    pub via_interconnects: Vec<String>,
    /// Individual physical conductors (FFC pins, harness wires, DirectMate pins)
    /// belonging to this electrical net for live 3D net highlighting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conductors: Vec<AssemblyConductorRef>,
    /// Intra-board closed Net Ties traversed by this electrical net.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intra_board_ties: Vec<IntraBoardTieEdge>,
    /// Explicit cross-board `NetBridge` IDs participating in this net.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_bridges: Vec<String>,
}

/// Unified cross-board electrical connectivity graph shared by ERC and live 3D
/// net highlighting.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrossBoardNetGraph {
    pub nets: Vec<CrossBoardNet>,
}

impl CrossBoardNetGraph {
    /// Look up the merged cross-board net containing `(board_id, net_name)`.
    pub fn find_by_board_net(&self, board_id: &str, net_name: &str) -> Option<&CrossBoardNet> {
        self.nets.iter().find(|n| {
            n.members
                .iter()
                .any(|m| m.board_id == board_id && m.net_name.eq_ignore_ascii_case(net_name))
        })
    }

    /// Look up the merged cross-board net containing a specific 3D conductor.
    pub fn find_by_conductor(&self, conductor: &AssemblyConductorRef) -> Option<&CrossBoardNet> {
        self.nets
            .iter()
            .find(|n| n.conductors.iter().any(|c| c == conductor))
    }
}

/// Complete cross-board electrical & 3D mechanical verification report.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyCheckReport {
    pub assembly_name: String,
    pub board_count: usize,
    pub interconnect_count: usize,
    pub cross_board_nets: Vec<CrossBoardNet>,
    #[serde(default)]
    pub net_graph: CrossBoardNetGraph,
    #[serde(default)]
    pub resolved_interconnects: Vec<ResolvedInterconnect>,
    pub resolved_ffcs: Vec<ResolvedFfc>,
    pub resolved_harnesses: Vec<ResolvedHarness>,
    pub findings: Vec<AssemblyFinding>,
}

impl AssemblyCheckReport {
    pub fn errors(&self) -> impl Iterator<Item = &AssemblyFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &AssemblyFinding> {
        self.findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Warning)
    }

    pub fn passed(&self) -> bool {
        !self
            .findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Error)
    }

    pub fn has_code(&self, code: &str) -> bool {
        self.findings.iter().any(|f| f.code == code)
    }
}

/// Optional verification toggles for multi-board assembly checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyCheckOptions {
    /// When `true`, derive realistic swept mating-plug + cable-overmold
    /// envelopes on every unmated external `MatingPort` and test them against
    /// evaluated SolidCraft mechanical enclosure meshes, emitting
    /// `assembly.mating_plug_enclosure_collision` (`FindingSeverity::Error`).
    ///
    /// Defaults to `false` so existing `assembly check` runs remain unchanged
    /// unless explicitly enabled.
    #[serde(default)]
    pub check_mating_plugs: bool,
}

/// Alias for [`AssemblyCheckReport`].
pub type AssemblyErcReport = AssemblyCheckReport;

/// Run full assembly verification using the pure-Rust [`AcyclicTreeSolver`].
/// Production callers (Desktop, CLI, Automation) should pass
/// `SolidCraftAssemblySolver` via [`check_assembly_with_solver`] or
/// [`check_assembly_with_mechanical_meshes`].
pub fn check_assembly(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
) -> Result<AssemblyCheckReport, String> {
    check_assembly_with_options(
        spec,
        projects,
        &AcyclicTreeSolver,
        &[],
        AssemblyCheckOptions::default(),
    )
}

/// Run full parametric mate solving via `solver`, flex/rigid-flex validation,
/// unified interconnect resolution, cross-board electrical continuity (including
/// intra-board Net Ties & cross-board Net Bridges), ERC, and mandatory 3D
/// interconnect/board/component/keepout collision & clearance checks.
pub fn check_assembly_with_solver(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    solver: &dyn AssemblySolver,
) -> Result<AssemblyCheckReport, String> {
    check_assembly_with_options(spec, projects, solver, &[], AssemblyCheckOptions::default())
}

/// Run full parametric mate solving via `solver` and full ERC including real
/// 3D solid-mesh enclosure interference (`assembly.enclosure_collision_3d`) and
/// connector opening/keepout clearance (`assembly.enclosure_opening_blocked`)
/// against `mechanical_meshes`.
pub fn check_assembly_with_mechanical_meshes(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    solver: &dyn AssemblySolver,
    mechanical_meshes: &[MechanicalSolidMesh],
) -> Result<AssemblyCheckReport, String> {
    check_assembly_with_options(
        spec,
        projects,
        solver,
        mechanical_meshes,
        AssemblyCheckOptions::default(),
    )
}

/// Run full parametric mate solving via `solver` and full ERC with explicit
/// [`AssemblyCheckOptions`] (such as opt-in physical mating-plug overmold vs.
/// enclosure collision verification).
pub fn check_assembly_with_options(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    solver: &dyn AssemblySolver,
    mechanical_meshes: &[MechanicalSolidMesh],
    options: AssemblyCheckOptions,
) -> Result<AssemblyCheckReport, String> {
    check_assembly_with_mechanical_state(
        spec,
        projects,
        solver,
        mechanical_meshes,
        &BTreeMap::new(),
        options,
    )
}

/// Run full parametric mate solving via `solver` and full ERC with solid
/// mechanical meshes, any linked mechanical load failures
/// (`unavailable_mechanicals`, keyed by `LinkedMechanicalRef::id`), and
/// explicit [`AssemblyCheckOptions`].
pub fn check_assembly_with_mechanical_state(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    solver: &dyn AssemblySolver,
    mechanical_meshes: &[MechanicalSolidMesh],
    unavailable_mechanicals: &BTreeMap<String, String>,
    options: AssemblyCheckOptions,
) -> Result<AssemblyCheckReport, String> {
    let resolved = ResolvedAssembly::solve_with_solver(spec, projects, solver)?;
    check_resolved_assembly_with_mechanical_state(
        spec,
        &resolved,
        projects,
        mechanical_meshes,
        unavailable_mechanicals,
        options,
    )
}

/// Run all ERC, continuity, and 3D collision checks against an already-solved
/// [`ResolvedAssembly`].
pub fn check_resolved_assembly(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
) -> Result<AssemblyCheckReport, String> {
    check_resolved_assembly_with_mechanical_state(
        spec,
        resolved,
        projects,
        &[],
        &BTreeMap::new(),
        AssemblyCheckOptions::default(),
    )
}

/// Run all ERC, continuity, 3D collision, and solid-mesh enclosure interference
/// / opening-clearance checks against an already-solved [`ResolvedAssembly`].
pub fn check_resolved_assembly_with_mechanical_meshes(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
    mechanical_meshes: &[MechanicalSolidMesh],
) -> Result<AssemblyCheckReport, String> {
    check_resolved_assembly_with_mechanical_state(
        spec,
        resolved,
        projects,
        mechanical_meshes,
        &BTreeMap::new(),
        AssemblyCheckOptions::default(),
    )
}

/// Run all ERC, continuity, 3D collision, solid-mesh enclosure interference /
/// opening-clearance, and optional mating-plug overmold collision checks against
/// an already-solved [`ResolvedAssembly`].
pub fn check_resolved_assembly_with_options(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
    mechanical_meshes: &[MechanicalSolidMesh],
    options: AssemblyCheckOptions,
) -> Result<AssemblyCheckReport, String> {
    check_resolved_assembly_with_mechanical_state(
        spec,
        resolved,
        projects,
        mechanical_meshes,
        &BTreeMap::new(),
        options,
    )
}

/// Run all ERC, continuity, 3D collision, solid-mesh enclosure interference /
/// opening-clearance, unavailable-mechanical geometry checks, and optional
/// mating-plug overmold collision checks against an already-solved
/// [`ResolvedAssembly`].
pub fn check_resolved_assembly_with_mechanical_state(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
    mechanical_meshes: &[MechanicalSolidMesh],
    unavailable_mechanicals: &BTreeMap<String, String>,
    options: AssemblyCheckOptions,
) -> Result<AssemblyCheckReport, String> {
    let mut findings: Vec<AssemblyFinding> = Vec::new();

    // 0. Surface kinematic mate solver conflicts, errors, compatibility issues, and under-constrained DOF.
    for conflict in &resolved.conflicts {
        findings.push(AssemblyFinding {
            code: "assembly.mate_conflict".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "Kinematic mate conflict on '{}' ({:?}): {}",
                conflict.mate_id, conflict.kind, conflict.message
            ),
            hint: Some(
                "Check hole/standoff alignment tolerances, grounded flags, or redundant rigid mates."
                    .into(),
            ),
            boards: conflict.boards.clone(),
            interconnect: None,
            at_mm: None,
        });
    }
    for err in &resolved.solver_errors {
        findings.push(AssemblyFinding {
            code: "assembly.mate_error".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "Mate '{}' could not be solved: {}",
                err.mate_id, err.message
            ),
            hint: Some("Verify that both referenced MatingPorts exist on their boards.".into()),
            boards: Vec::new(),
            interconnect: None,
            at_mm: None,
        });
    }
    for (mate_id, compat) in &resolved.mate_compatibility {
        for issue in &compat.issues {
            findings.push(AssemblyFinding {
                code: issue.code.clone(),
                severity: issue.severity,
                message: format!("Mate '{mate_id}': {}", issue.message),
                hint: Some("Verify port interface compatibility and keying clocking angle.".into()),
                boards: Vec::new(),
                interconnect: None,
                at_mm: None,
            });
        }
    }
    if !spec.mates.is_empty() {
        for (bid, rb) in &resolved.boards {
            if !rb.grounded && rb.dof > 0 {
                findings.push(AssemblyFinding {
                    code: "assembly.board_underconstrained".into(),
                    severity: FindingSeverity::Warning,
                    message: format!(
                        "Board '{}' is under-constrained with {} remaining degree(s) of freedom",
                        bid, rb.dof
                    ),
                    hint: Some(
                        "Add a second standoff/coaxial mate or rigid connector mate to fully constrain the board."
                            .into(),
                    ),
                    boards: vec![bid.clone()],
                    interconnect: None,
                    at_mm: Some(rb.transform.translation),
                });
            }
        }
    }

    // 1. Validate flex & rigid-flex board substrates (bend radii, overlap, stiffeners).
    for board in &spec.boards {
        if let Some(project) = projects.get(&board.id).copied() {
            let bounds = project.board().bounds();
            findings.extend(validate_flex_board_with_stackup(
                board,
                Some(&project.stackup),
                (bounds.min, bounds.max),
            ));
        }
    }

    // 2. Resolve every connection uniformly through `InterconnectModel`.
    let resolved_interconnects = resolve_all_interconnects(spec, resolved, projects)?;

    // 3. Build unified CrossBoardNetGraph:
    //    (a) board nets,
    //    (b) intra-board closed Net Ties via `sparksmith_core::instances::ties::rows(project)`,
    //    (c) inter-board electrical edges (recording per-pin AssemblyConductorRef),
    //    (d) explicit cross-board NetBridges.
    let mut uf = NetUnionFind::default();
    let mut edge_links: Vec<(usize, usize, String, AssemblyConductorRef)> = Vec::new();
    let mut tie_links: Vec<(usize, IntraBoardTieEdge)> = Vec::new();
    let mut bridge_links: Vec<(usize, String)> = Vec::new();
    let mut pin_cache: BTreeMap<(String, String), Option<ConnectorPins>> = BTreeMap::new();

    // (a) + (b) Intra-board nets and closed Net Ties (`Copper`, `ZeroOhm`, closed `SolderJumper`).
    for board in &spec.boards {
        let Some(project) = projects.get(&board.id).copied() else {
            continue;
        };
        for tie in ties::rows(project) {
            if tie.state != JumperState::Closed {
                continue;
            }
            let net_names: Vec<String> = tie
                .ends
                .values()
                .flatten()
                .filter_map(|net_id| project.net(*net_id))
                .map(|n| n.name.clone())
                .filter(|name| !name.is_empty())
                .collect();
            if net_names.len() < 2 {
                continue;
            }
            let first = &net_names[0];
            let i0 = uf.intern(&board.id, first);
            for other in net_names.iter().skip(1) {
                if !other.eq_ignore_ascii_case(first) {
                    let i1 = uf.intern(&board.id, other);
                    uf.union(i0, i1);
                    tie_links.push((
                        i0,
                        IntraBoardTieEdge {
                            board_id: board.id.clone(),
                            designator: tie.designator.clone(),
                            net_a: first.clone(),
                            net_b: other.clone(),
                        },
                    ));
                }
            }
        }
    }

    // (c) Inter-board electrical edges from all resolved connections.
    for ric in &resolved_interconnects {
        findings.extend(ric.mechanical_findings.iter().cloned());

        let mut signal_count = 0usize;
        let mut ground_linked = false;
        let mut touched_boards: BTreeSet<String> = BTreeSet::new();

        for edge in &ric.electrical_edges {
            touched_boards.insert(edge.from_board.clone());
            touched_boards.insert(edge.to_board.clone());

            let net_a = pin_cache
                .entry((edge.from_board.clone(), edge.from_connector.clone()))
                .or_insert_with(|| {
                    connector_pins_silent(projects, &edge.from_board, &edge.from_connector)
                })
                .as_ref()
                .and_then(|p| p.net_of(&edge.from_pin));

            let net_b = pin_cache
                .entry((edge.to_board.clone(), edge.to_connector.clone()))
                .or_insert_with(|| {
                    connector_pins_silent(projects, &edge.to_board, &edge.to_connector)
                })
                .as_ref()
                .and_then(|p| p.net_of(&edge.to_pin));

            match (net_a, net_b) {
                (Some(na), Some(nb)) => {
                    let da = classify_net_name(&na);
                    let db = classify_net_name(&nb);
                    if da == NetDomain::Ground && db == NetDomain::Ground {
                        ground_linked = true;
                    } else if da == NetDomain::Signal || db == NetDomain::Signal {
                        signal_count += 1;
                    }

                    // Decision D2: when mated pins join differing net names without a covering
                    // NetBridge, still propagate continuity AND emit `assembly.net_name_mismatch` Warning.
                    if !na.eq_ignore_ascii_case(&nb) {
                        let covered = spec.net_bridges.iter().any(|br| {
                            br.matches_edge(&ric.id, &edge.from_board, &na, &edge.to_board, &nb)
                        });
                        if !covered {
                            findings.push(AssemblyFinding {
                                code: "assembly.net_name_mismatch".into(),
                                severity: FindingSeverity::Warning,
                                message: format!(
                                    "{} '{}' ({}, pin {}↔{}) joins differing net names '{}:{}' ↔ '{}:{}' without an explicit NetBridge",
                                    ric.kind_label,
                                    ric.id,
                                    edge.label,
                                    edge.conductor.pin_a,
                                    edge.conductor.pin_b,
                                    edge.from_board,
                                    na,
                                    edge.to_board,
                                    nb
                                ),
                                hint: Some(format!(
                                    "Approve as a NetBridge between '{}:{}' and '{}:{}' (SignalAlias / StarGround / ShieldBond) or fix the pin mapping.",
                                    edge.from_board, na, edge.to_board, nb
                                )),
                                boards: vec![edge.from_board.clone(), edge.to_board.clone()],
                                interconnect: Some(ric.id.clone()),
                                at_mm: None,
                            });
                        }
                    }

                    let ia = uf.intern(&edge.from_board, &na);
                    let ib = uf.intern(&edge.to_board, &nb);
                    uf.union(ia, ib);
                    edge_links.push((ia, ib, ric.id.clone(), edge.conductor.clone()));
                }
                (Some(na), None) => {
                    findings.push(AssemblyFinding {
                        code: "assembly.unconnected_pin".into(),
                        severity: FindingSeverity::Warning,
                        message: format!(
                            "{} '{}' ({}) connects {}:{} pin {} (net '{}') to unconnected {}:{} pin {}",
                            ric.kind_label,
                            ric.id,
                            edge.label,
                            edge.from_board,
                            edge.from_connector,
                            edge.from_pin,
                            na,
                            edge.to_board,
                            edge.to_connector,
                            edge.to_pin
                        ),
                        hint: Some(
                            "Verify intended no-connect or route the mating pin on the target board."
                                .into(),
                        ),
                        boards: vec![edge.from_board.clone(), edge.to_board.clone()],
                        interconnect: Some(ric.id.clone()),
                        at_mm: None,
                    });
                }
                (None, Some(nb)) => {
                    findings.push(AssemblyFinding {
                        code: "assembly.unconnected_pin".into(),
                        severity: FindingSeverity::Warning,
                        message: format!(
                            "{} '{}' ({}) connects unconnected {}:{} pin {} to {}:{} pin {} (net '{}')",
                            ric.kind_label,
                            ric.id,
                            edge.label,
                            edge.from_board,
                            edge.from_connector,
                            edge.from_pin,
                            edge.to_board,
                            edge.to_connector,
                            edge.to_pin,
                            nb
                        ),
                        hint: Some(
                            "Verify intended no-connect or route the mating pin on the source board."
                                .into(),
                        ),
                        boards: vec![edge.from_board.clone(), edge.to_board.clone()],
                        interconnect: Some(ric.id.clone()),
                        at_mm: None,
                    });
                }
                (None, None) => {}
            }
        }

        if !ric.isolated && signal_count > 0 && !ground_linked {
            findings.push(AssemblyFinding {
                code: "assembly.missing_return_path".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "{} '{}' carries {signal_count} signal net(s) with no GND return path",
                    ric.kind_label, ric.id
                ),
                hint: Some(
                    "Assign at least one conductor/pin pair on this connection to GND/VSS for signal return current."
                        .into(),
                ),
                boards: touched_boards.into_iter().collect(),
                interconnect: Some(ric.id.clone()),
                at_mm: None,
            });
        }
    }

    // (d) Explicit cross-board NetBridges.
    for br in &spec.net_bridges {
        let ia = uf.intern(&br.board_a, &br.net_a);
        let ib = uf.intern(&br.board_b, &br.net_b);
        uf.union(ia, ib);
        bridge_links.push((ia, br.id.clone()));
    }

    // 4. Build unified CrossBoardNetGraph and check voltage-domain mismatches & PWR-GND shorts.
    let cross_board_nets = build_cross_board_nets(&mut uf, &edge_links, &tie_links, &bridge_links);
    check_merged_net_domains(&cross_board_nets, &mut findings);
    let net_graph = CrossBoardNetGraph {
        nets: cross_board_nets.clone(),
    };

    // 5. Run 3D bounding-volume collision, mandatory 3D interconnect collision,
    //    and port keepout clearance checks.
    let min_clearance_mm = spec
        .min_clearance_nm
        .map_or(DEFAULT_MIN_CLEARANCE_MM, |c| c.to_mm_f64());
    check_3d_collisions_and_clearance(
        spec,
        resolved,
        &resolved_interconnects,
        projects,
        min_clearance_mm,
        mechanical_meshes,
        unavailable_mechanicals,
        options,
        &mut findings,
    );

    let resolved_ffcs: Vec<ResolvedFfc> = resolved_interconnects
        .iter()
        .filter_map(|r| r.ffc().cloned())
        .collect();
    let resolved_harnesses: Vec<ResolvedHarness> = resolved_interconnects
        .iter()
        .filter_map(|r| r.harness().cloned())
        .collect();

    Ok(AssemblyCheckReport {
        assembly_name: spec.name.clone(),
        board_count: spec.boards.len(),
        interconnect_count: spec.connections.len(),
        cross_board_nets,
        net_graph,
        resolved_interconnects,
        resolved_ffcs,
        resolved_harnesses,
        findings,
    })
}

// ---------------------------------------------------------------------------
// Union-Find net graph
// ---------------------------------------------------------------------------

#[derive(Default)]
struct NetUnionFind {
    nodes: Vec<(String, String)>,
    index: BTreeMap<(String, String), usize>,
    parent: Vec<usize>,
}

impl NetUnionFind {
    fn intern(&mut self, board_id: &str, net_name: &str) -> usize {
        let key = (board_id.to_owned(), net_name.to_owned());
        if let Some(&idx) = self.index.get(&key) {
            return idx;
        }
        let idx = self.nodes.len();
        self.nodes.push(key.clone());
        self.index.insert(key, idx);
        self.parent.push(idx);
        idx
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

fn build_cross_board_nets(
    uf: &mut NetUnionFind,
    edges: &[(usize, usize, String, AssemblyConductorRef)],
    ties: &[(usize, IntraBoardTieEdge)],
    bridges: &[(usize, String)],
) -> Vec<CrossBoardNet> {
    let mut members_by_root: BTreeMap<usize, BTreeSet<BoardNetMember>> = BTreeMap::new();
    for idx in 0..uf.nodes.len() {
        let root = uf.find(idx);
        let (bid, nname) = uf.nodes[idx].clone();
        let domain = classify_net_name(&nname);
        members_by_root
            .entry(root)
            .or_default()
            .insert(BoardNetMember {
                board_id: bid,
                net_name: nname,
                domain,
            });
    }
    let mut ics_by_root: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut conductors_by_root: BTreeMap<usize, BTreeSet<AssemblyConductorRef>> = BTreeMap::new();
    for (a, _, ic, cond) in edges {
        let root = uf.find(*a);
        ics_by_root.entry(root).or_default().insert(ic.clone());
        conductors_by_root
            .entry(root)
            .or_default()
            .insert(cond.clone());
    }
    let mut ties_by_root: BTreeMap<usize, BTreeSet<IntraBoardTieEdge>> = BTreeMap::new();
    for (a, tie) in ties {
        let root = uf.find(*a);
        ties_by_root.entry(root).or_default().insert(tie.clone());
    }
    let mut bridges_by_root: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (a, br_id) in bridges {
        let root = uf.find(*a);
        bridges_by_root
            .entry(root)
            .or_default()
            .insert(br_id.clone());
    }

    let mut out = Vec::new();
    for (root, members) in members_by_root {
        let members_vec: Vec<BoardNetMember> = members.into_iter().collect();
        let canonical_name = members_vec
            .first()
            .map(|m| m.net_name.clone())
            .unwrap_or_default();
        let via_interconnects: Vec<String> = ics_by_root
            .remove(&root)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        let conductors: Vec<AssemblyConductorRef> = conductors_by_root
            .remove(&root)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        let intra_board_ties: Vec<IntraBoardTieEdge> = ties_by_root
            .remove(&root)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        let net_bridges: Vec<String> = bridges_by_root
            .remove(&root)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        out.push(CrossBoardNet {
            canonical_name,
            members: members_vec,
            via_interconnects,
            conductors,
            intra_board_ties,
            net_bridges,
        });
    }
    out
}

/// Classify a net name into Ground, known-voltage Power (mV), named Power, or Signal.
pub fn classify_net_name(name: &str) -> NetDomain {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return NetDomain::Signal;
    }
    let tokens: Vec<&str> = upper
        .split(['_', '-', '/', ' ', '+'])
        .filter(|t| !t.is_empty())
        .collect();

    let is_gnd_token = |t: &str| {
        matches!(
            t,
            "GND"
                | "AGND"
                | "DGND"
                | "PGND"
                | "GNDA"
                | "GNDD"
                | "GNDP"
                | "VSS"
                | "AVSS"
                | "DVSS"
                | "0V"
                | "GROUND"
                | "RTN"
                | "COM"
        )
    };
    if is_gnd_token(&upper) || tokens.iter().any(|t| is_gnd_token(t)) {
        return NetDomain::Ground;
    }

    if tokens.contains(&"VBUS") || upper == "VBUS" || upper.starts_with("VBUS_") {
        return NetDomain::PowerMv(5000);
    }
    for tok in &tokens {
        if let Some(mv) = parse_voltage_token_mv(tok) {
            return NetDomain::PowerMv(mv);
        }
    }

    let is_pwr_token = |t: &str| {
        matches!(
            t,
            "VCC"
                | "VDD"
                | "AVDD"
                | "DVDD"
                | "AVCC"
                | "DVCC"
                | "VBAT"
                | "VIN"
                | "VRAW"
                | "VSYS"
                | "PWR"
        )
    };
    if tokens.iter().any(|t| is_pwr_token(t)) {
        return NetDomain::PowerNamed(upper);
    }

    NetDomain::Signal
}

fn parse_voltage_token_mv(tok: &str) -> Option<u32> {
    if let Some(v_pos) = tok.find('V') {
        let left = &tok[..v_pos];
        let right = &tok[v_pos + 1..];
        if !left.is_empty() && left.bytes().all(|b| b.is_ascii_digit()) {
            let whole: u32 = left.parse().ok()?;
            if right.is_empty() {
                if (1..=60).contains(&whole) {
                    return whole.checked_mul(1000);
                }
            } else if right.bytes().all(|b| b.is_ascii_digit()) && right.len() <= 3 {
                let frac_raw: u32 = right.parse().ok()?;
                let scale = match right.len() {
                    1 => 100,
                    2 => 10,
                    _ => 1,
                };
                let mv = whole.checked_mul(1000)?.checked_add(frac_raw * scale)?;
                if (500..=60_000).contains(&mv) {
                    return Some(mv);
                }
            }
        }
        if right.is_empty()
            && let Some(dot_pos) = left.find('.')
        {
            let w_str = &left[..dot_pos];
            let f_str = &left[dot_pos + 1..];
            if !w_str.is_empty()
                && !f_str.is_empty()
                && w_str.bytes().all(|b| b.is_ascii_digit())
                && f_str.bytes().all(|b| b.is_ascii_digit())
                && f_str.len() <= 3
            {
                let whole: u32 = w_str.parse().ok()?;
                let frac: u32 = f_str.parse().ok()?;
                let scale = match f_str.len() {
                    1 => 100,
                    2 => 10,
                    _ => 1,
                };
                let mv = whole.checked_mul(1000)?.checked_add(frac * scale)?;
                if (500..=60_000).contains(&mv) {
                    return Some(mv);
                }
            }
        }
    }
    None
}

fn check_merged_net_domains(nets: &[CrossBoardNet], findings: &mut Vec<AssemblyFinding>) {
    for net in nets {
        let mut has_gnd = false;
        let mut gnd_labels = Vec::new();
        let mut power_mvs: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let mut power_named: Vec<String> = Vec::new();
        let mut boards: BTreeSet<String> = BTreeSet::new();

        for m in &net.members {
            boards.insert(m.board_id.clone());
            let label = format!("{}:{}", m.board_id, m.net_name);
            match &m.domain {
                NetDomain::Ground => {
                    has_gnd = true;
                    gnd_labels.push(label);
                }
                NetDomain::PowerMv(mv) => {
                    power_mvs.entry(*mv).or_default().push(label);
                }
                NetDomain::PowerNamed(_) => {
                    power_named.push(label);
                }
                NetDomain::Signal => {}
            }
        }

        let via = net.via_interconnects.first().cloned();
        let board_list: Vec<String> = boards.into_iter().collect();

        if has_gnd && (!power_mvs.is_empty() || !power_named.is_empty()) {
            let mut pwr_labels: Vec<String> = power_mvs.values().flatten().cloned().collect();
            pwr_labels.extend(power_named.iter().cloned());
            findings.push(AssemblyFinding {
                code: "assembly.power_ground_short".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "Power rail(s) [{}] shorted to ground [{}] across connection(s) [{}]",
                    pwr_labels.join(", "),
                    gnd_labels.join(", "),
                    net.via_interconnects.join(", ")
                ),
                hint: Some(
                    "Check connector pinout or FFC contact-side orientation (a pin 1 <-> pin N flip often shorts PWR to GND)."
                        .into(),
                ),
                boards: board_list.clone(),
                interconnect: via.clone(),
                at_mm: None,
            });
        }

        if power_mvs.len() >= 2 {
            let voltages: Vec<(u32, &Vec<String>)> =
                power_mvs.iter().map(|(k, v)| (*k, v)).collect();
            let lo = voltages.first().map_or(0, |(v, _)| *v);
            let hi = voltages.last().map_or(0, |(v, _)| *v);
            if hi.saturating_sub(lo) >= 100 {
                let desc: Vec<String> = voltages
                    .iter()
                    .map(|(mv, labels)| {
                        format!("{:.2}V ({})", f64::from(*mv) / 1000.0, labels.join(", "))
                    })
                    .collect();
                findings.push(AssemblyFinding {
                    code: "assembly.voltage_domain_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Voltage-domain mismatch across connection(s) [{}]: {} are tied together",
                        net.via_interconnects.join(", "),
                        desc.join(" <-> ")
                    ),
                    hint: Some(
                        "Insert a level shifter / regulator or correct the cross-board power rail assignment."
                            .into(),
                    ),
                    boards: board_list,
                    interconnect: via,
                    at_mm: None,
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3D board, component, interconnect & port-keepout collision/clearance checks
// ---------------------------------------------------------------------------

struct BodyVolume {
    board_id: String,
    designator: Option<String>,
    label: String,
    aabb: Aabb3,
}

#[allow(clippy::too_many_arguments)]
fn check_3d_collisions_and_clearance(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    resolved_interconnects: &[ResolvedInterconnect],
    projects: &BTreeMap<String, &Project>,
    min_clearance_mm: f64,
    mechanical_meshes: &[MechanicalSolidMesh],
    unavailable_mechanicals: &BTreeMap<String, String>,
    options: AssemblyCheckOptions,
    findings: &mut Vec<AssemblyFinding>,
) {
    // Collect mated component pairs from both `AssemblySpec::mates` and `DirectMate` connections.
    let mut mated_pairs: BTreeSet<((String, String), (String, String))> = BTreeSet::new();
    let mut register_mate = |b1: &str, c1: &str, b2: &str, c2: &str| {
        let k1 = (b1.to_owned(), c1.to_ascii_uppercase());
        let k2 = (b2.to_owned(), c2.to_ascii_uppercase());
        if k1 <= k2 {
            mated_pairs.insert((k1, k2));
        } else {
            mated_pairs.insert((k2, k1));
        }
    };
    let mut mated_component_to_board: BTreeSet<(String, String, String)> = BTreeSet::new();
    for m in &spec.mates {
        if m.suppressed {
            continue;
        }
        match (&m.port_a, &m.port_b) {
            (
                PortRef::Component {
                    board: ba,
                    designator: da,
                    ..
                },
                PortRef::Component {
                    board: bb,
                    designator: db,
                    ..
                },
            ) => register_mate(ba, da, bb, db),
            (
                PortRef::Component {
                    board: ba,
                    designator: da,
                    ..
                },
                PortRef::BoardHole { board: bb, .. },
            ) => {
                mated_component_to_board.insert((ba.clone(), da.to_ascii_uppercase(), bb.clone()));
            }
            (
                PortRef::BoardHole { board: ba, .. },
                PortRef::Component {
                    board: bb,
                    designator: db,
                    ..
                },
            ) => {
                mated_component_to_board.insert((bb.clone(), db.to_ascii_uppercase(), ba.clone()));
            }
            _ => {}
        }
    }
    for ric in resolved_interconnects {
        for ((b1, c1), (b2, c2)) in &ric.mated_connector_pairs {
            register_mate(b1, c1, b2, c2);
        }
    }

    let is_mated = |a: &BodyVolume, b: &BodyVolume| -> bool {
        match (&a.designator, &b.designator) {
            (Some(da), Some(db)) => {
                let k1 = (a.board_id.clone(), da.to_ascii_uppercase());
                let k2 = (b.board_id.clone(), db.to_ascii_uppercase());
                if k1 <= k2 {
                    mated_pairs.contains(&(k1, k2))
                } else {
                    mated_pairs.contains(&(k2, k1))
                }
            }
            (Some(da), None) => mated_component_to_board.contains(&(
                a.board_id.clone(),
                da.to_ascii_uppercase(),
                b.board_id.clone(),
            )),
            (None, Some(db)) => mated_component_to_board.contains(&(
                b.board_id.clone(),
                db.to_ascii_uppercase(),
                a.board_id.clone(),
            )),
            (None, None) => false,
        }
    };

    let mut volumes: Vec<BodyVolume> = Vec::new();
    for (bid, rb) in &resolved.boards {
        volumes.push(BodyVolume {
            board_id: bid.clone(),
            designator: None,
            label: format!("board '{bid}' substrate"),
            aabb: rb.substrate_aabb,
        });
        let Some(project) = projects.get(bid).copied() else {
            continue;
        };
        for placement in &project.placements {
            let Some(inst) = project.instance(placement.instance) else {
                continue;
            };
            if !completeness::assembly(project, inst).populated() {
                continue;
            }
            let Some(physical) = instances::variants::fitted(project, inst).physical else {
                continue;
            };
            let pkg = &physical.package.definition;
            let [lo, hi] = match &pkg.model {
                PackageModel::PartFile(part) => part.derived.bounds(),
                _ => {
                    let corners = pkg.envelope_corners();
                    let Some(bb) = Aabb3::from_points(corners) else {
                        continue;
                    };
                    [bb.min, bb.max]
                }
            };
            let Ok(model_to_board) = layout::model_to_board(placement, pkg, &project.stackup)
            else {
                continue;
            };
            let model_to_asm = rb.transform.then(&model_to_board);
            let aabb = Aabb3::from_local_box(lo, hi, &model_to_asm);
            volumes.push(BodyVolume {
                board_id: bid.clone(),
                designator: Some(inst.designator.clone()),
                label: format!("{bid}:{}", inst.designator),
                aabb,
            });
        }
    }

    // A. Cross-board substrate & component AABB collisions / clearances.
    for (i, a) in volumes.iter().enumerate() {
        for b in volumes.iter().skip(i + 1) {
            if a.board_id == b.board_id || is_mated(a, b) {
                continue;
            }
            let pen = a.aabb.penetration(&b.aabb, 0.05);
            if pen > 0.0 {
                let mid = [
                    (a.aabb.center()[0] + b.aabb.center()[0]) * 0.5,
                    (a.aabb.center()[1] + b.aabb.center()[1]) * 0.5,
                    (a.aabb.center()[2] + b.aabb.center()[2]) * 0.5,
                ];
                findings.push(AssemblyFinding {
                    code: "assembly.collision_3d".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "3D collision between {} and {} (overlap {:.2} mm)",
                        a.label, b.label, pen
                    ),
                    hint: Some(
                        "Increase board stack height / standoff clearance or relocate colliding parts."
                            .into(),
                    ),
                    boards: vec![a.board_id.clone(), b.board_id.clone()],
                    interconnect: None,
                    at_mm: Some(mid),
                });
            } else if min_clearance_mm > 0.0 {
                let dist = a.aabb.distance(&b.aabb);
                if dist < min_clearance_mm - 1e-4 {
                    findings.push(AssemblyFinding {
                        code: "assembly.clearance_3d".into(),
                        severity: FindingSeverity::Warning,
                        message: format!(
                            "3D clearance between {} and {} is {:.2} mm (< {:.2} mm minimum)",
                            a.label, b.label, dist, min_clearance_mm
                        ),
                        hint: Some(
                            "Verify mechanical tolerance stackup or increase spacing.".into(),
                        ),
                        boards: vec![a.board_id.clone(), b.board_id.clone()],
                        interconnect: None,
                        at_mm: Some(a.aabb.center()),
                    });
                }
            }
        }
    }

    // B. Mandatory 3D Interconnect Collision ERC (`assembly.interconnect_collision_3d`):
    //    Check every swept FFC / harness free-span segment against all board substrates
    //    and populated component AABBs (excluding the legal connector seating zones!).
    for ric in resolved_interconnects {
        let mut reported_targets: BTreeSet<String> = BTreeSet::new();
        for seg in &ric.collision_sweeps {
            for vol in &volumes {
                // Skip the mated connector housings that this interconnect legally seats into.
                if let Some(des) = &vol.designator
                    && seg
                        .mated_connectors
                        .iter()
                        .any(|(b, c)| b == &vol.board_id && c.eq_ignore_ascii_case(des))
                {
                    continue;
                }
                let expand = (seg.radius_mm - 0.03).max(-0.02);
                let test_box = vol.aabb.expanded(expand);
                if let Some(t_hit) = test_box.intersect_segment(seg.start_mm, seg.end_mm) {
                    if !reported_targets.insert(vol.label.clone()) {
                        continue;
                    }
                    let hit_pt = [
                        seg.start_mm[0] + (seg.end_mm[0] - seg.start_mm[0]) * t_hit,
                        seg.start_mm[1] + (seg.end_mm[1] - seg.start_mm[1]) * t_hit,
                        seg.start_mm[2] + (seg.end_mm[2] - seg.start_mm[2]) * t_hit,
                    ];
                    findings.push(AssemblyFinding {
                        code: "assembly.interconnect_collision_3d".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "{} intersects {} at ({:.2}, {:.2}, {:.2}) mm",
                            seg.label, vol.label, hit_pt[0], hit_pt[1], hit_pt[2]
                        ),
                        hint: Some(
                            "Re-orient the connector port, add clearance waypoints, or use obstacle-aware edge routing so the cable clears all FR-4 boards and components."
                                .into(),
                        ),
                        boards: vec![vol.board_id.clone()],
                        interconnect: Some(ric.id.clone()),
                        at_mm: Some(hit_pt),
                    });
                }
            }
        }
    }

    // C. Port Keepout ERC (`assembly.port_keepout_violation`):
    //    Check declared PortKeepout envelopes (plug/actuator clearance) against
    //    neighboring boards & non-mated components.
    for (bid, rb) in &resolved.boards {
        let Some(project) = projects.get(bid).copied() else {
            continue;
        };
        for placed in all_board_ports(project) {
            let Some(keepout) = placed.keepout else {
                continue;
            };
            let self_des = match &placed.owner {
                sparksmith_core::interface::package::PlacedPortOwner::Component {
                    designator,
                    ..
                } => Some(designator.as_str()),
                sparksmith_core::interface::package::PlacedPortOwner::BoardHole { .. }
                | sparksmith_core::interface::package::PlacedPortOwner::Mechanical { .. }
                | sparksmith_core::interface::package::PlacedPortOwner::FaceFrame { .. } => None,
            };

            let origin = rb.transform.apply(placed.origin_mm);
            let z_ax = rb.transform.apply_vector(placed.mating_axis);
            let x_ax = rb.transform.apply_vector(placed.index_axis);
            let y_ax = rb.transform.apply_vector(placed.normal_axis);
            let hx = keepout.aperture_mm[0] * 0.5;
            let hy = keepout.aperture_mm[1] * 0.5;
            let z0 = 0.25;
            let z1 = keepout.reach_mm;
            if z1 <= z0 {
                continue;
            }
            let mut corners = Vec::with_capacity(8);
            for &sx in &[-hx, hx] {
                for &sy in &[-hy, hy] {
                    for &sz in &[z0, z1] {
                        let p = add3(
                            add3(origin, scale3(x_ax, sx)),
                            add3(scale3(y_ax, sy), scale3(z_ax, sz)),
                        );
                        corners.push(p);
                    }
                }
            }
            let Some(keepout_aabb) = Aabb3::from_points(corners) else {
                continue;
            };

            for vol in &volumes {
                // Never self-collide with the port's own component or its own board substrate.
                if vol.board_id == *bid {
                    if vol.designator.is_none() {
                        continue;
                    }
                    if let (Some(sd), Some(vd)) = (self_des, vol.designator.as_deref())
                        && sd.eq_ignore_ascii_case(vd)
                    {
                        continue;
                    }
                }
                if let (Some(sd), Some(vd)) = (self_des, vol.designator.as_deref()) {
                    let k1 = (bid.clone(), sd.to_ascii_uppercase());
                    let k2 = (vol.board_id.clone(), vd.to_ascii_uppercase());
                    let mated = if k1 <= k2 {
                        mated_pairs.contains(&(k1, k2))
                    } else {
                        mated_pairs.contains(&(k2, k1))
                    };
                    if mated {
                        continue;
                    }
                }
                let pen = keepout_aabb.penetration(&vol.aabb, 0.05);
                if pen > 0.0 {
                    let port_label = match self_des {
                        Some(d) => format!("{bid}:{d}:{}", placed.name),
                        None => format!("{bid}:{}", placed.name),
                    };
                    findings.push(AssemblyFinding {
                        code: "assembly.port_keepout_violation".into(),
                        severity: FindingSeverity::Warning,
                        message: format!(
                            "Port keepout for '{port_label}' is encroached by {} ({pen:.2} mm)",
                            vol.label
                        ),
                        hint: Some(
                            "Increase clearance in front of the connector for cable insertion or actuator flip space."
                                .into(),
                        ),
                        boards: if vol.board_id == *bid {
                            vec![bid.clone()]
                        } else {
                            vec![bid.clone(), vol.board_id.clone()]
                        },
                        interconnect: None,
                        at_mm: Some(keepout_aabb.center()),
                    });
                }
            }
        }
    }

    // D. Linked mechanical design keep-in envelopes.
    for lm in &spec.linked_mechanicals {
        let Some(keep_in) = resolved
            .mechanicals
            .get(&lm.id)
            .and_then(|rm| rm.inner_bounds)
        else {
            continue;
        };
        let mech_label = match lm.name.as_deref().filter(|s| !s.is_empty()) {
            Some(name) if name != lm.id => format!("{name} ({})", lm.id),
            _ => lm.id.clone(),
        };
        for vol in &volumes {
            let outside = (0..3).any(|k| {
                vol.aabb.min[k] < keep_in.min[k] - 0.05 || vol.aabb.max[k] > keep_in.max[k] + 0.05
            });
            if outside {
                findings.push(AssemblyFinding {
                    code: "assembly.linked_mechanical_violation".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "{} extends outside linked mechanical design '{mech_label}' keep-in bounds",
                        vol.label
                    ),
                    hint: Some(
                        "Adjust board placement or component height to fit within the linked mechanical design."
                            .into(),
                    ),
                    boards: vec![vol.board_id.clone()],
                    interconnect: None,
                    at_mm: Some(vol.aabb.center()),
                });
            }
        }
    }

    // D2. Unloadable / missing linked mechanical geometry (`assembly.geometry_unavailable`):
    //     Emit an error finding for every linked mechanical entry that failed to load,
    //     even when `mechanical_meshes` is empty so a missing/corrupt enclosure never
    //     produces a falsely clean collision report.
    for (mech_id, reason) in unavailable_mechanicals {
        let mech_label = spec
            .linked_mechanicals
            .iter()
            .find(|lm| lm.id == *mech_id)
            .map(|lm| match lm.name.as_deref().filter(|s| !s.is_empty()) {
                Some(name) if name != lm.id => format!("{name} ({})", lm.id),
                _ => lm.id.clone(),
            })
            .unwrap_or_else(|| mech_id.clone());
        findings.push(AssemblyFinding {
            code: "assembly.geometry_unavailable".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "Linked mechanical geometry for '{mech_label}' could not be loaded: {reason}"
            ),
            hint: Some(
                "Verify the linked .sc / .solidcraft file exists, is readable, and contains valid SolidCraft geometry so 3D collision checks can run."
                    .into(),
            ),
            boards: Vec::new(),
            interconnect: None,
            at_mm: resolved
                .mechanicals
                .get(mech_id)
                .map(|rm| rm.transform.translation),
        });
    }

    // E, F & G. Real 3D Solid-Mesh Enclosure Interference, Opening-Clearance, and
    //           optional Mating-Plug Overmold ERC:
    //           Test actual triangulated SolidCraft mechanical bodies against every
    //           board substrate, populated 3D component body, connector opening/port
    //           keepout envelope, and (when `options.check_mating_plugs`) swept
    //           mating plug + cable overmold prisms on unmated external ports.
    if !mechanical_meshes.is_empty() {
        check_solid_mechanical_interference(
            spec,
            resolved,
            resolved_interconnects,
            projects,
            &volumes,
            mechanical_meshes,
            options,
            findings,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn check_solid_mechanical_interference(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    resolved_interconnects: &[ResolvedInterconnect],
    projects: &BTreeMap<String, &Project>,
    volumes: &[BodyVolume],
    mechanical_meshes: &[MechanicalSolidMesh],
    options: AssemblyCheckOptions,
    findings: &mut Vec<AssemblyFinding>,
) {
    let prepared: Vec<PreparedSolidMesh> = mechanical_meshes
        .iter()
        .filter(|m| !m.triangles.is_empty())
        .map(PreparedSolidMesh::build)
        .filter(|p| p.triangle_count() > 0)
        .collect();
    if prepared.is_empty() {
        return;
    }

    let mech_names: BTreeMap<&str, String> = spec
        .linked_mechanicals
        .iter()
        .map(|lm| {
            let label = match lm.name.as_deref().filter(|s| !s.is_empty()) {
                Some(name) if name != lm.id => format!("{name} ({})", lm.id),
                _ => lm.id.clone(),
            };
            (lm.id.as_str(), label)
        })
        .collect();

    let format_body_label = |mesh: &PreparedSolidMesh| -> String {
        let mech_label = mech_names
            .get(mesh.mechanical_id.as_str())
            .map(String::as_str)
            .unwrap_or(mesh.mechanical_id.as_str());
        if mesh.body_name.is_empty() || mesh.body_name == mech_label {
            format!("'{mech_label}'")
        } else {
            format!("'{mech_label}' (body '{}')", mesh.body_name)
        }
    };

    // E. Solid Enclosure vs. Board Substrate & 3D Component Bodies (`assembly.enclosure_collision_3d`).
    for vol in volumes {
        for mesh in &prepared {
            if let Some(hit) = mesh.intersect_aabb(&vol.aabb, FLUSH_TOL_MM) {
                let body_label = format_body_label(mesh);
                let message = if hit.fully_contained {
                    format!(
                        "3D enclosure collision: {} is buried inside solid mechanical body {}",
                        vol.label, body_label
                    )
                } else {
                    format!(
                        "3D enclosure collision: {} intersects solid mechanical body {} at ({:.2}, {:.2}, {:.2}) mm",
                        vol.label, body_label, hit.at_mm[0], hit.at_mm[1], hit.at_mm[2]
                    )
                };
                findings.push(AssemblyFinding {
                    code: "assembly.enclosure_collision_3d".into(),
                    severity: FindingSeverity::Error,
                    message,
                    hint: Some(
                        "Adjust enclosure wall or cutout geometry, increase standoff clearance, or relocate the colliding component."
                            .into(),
                    ),
                    boards: vec![vol.board_id.clone()],
                    interconnect: None,
                    at_mm: Some(hit.at_mm),
                });
            }
        }
    }

    // Collect board ports explicitly mated directly to a linked mechanical body so
    // intentional mechanical-to-port mates do not trigger `enclosure_opening_blocked`.
    let mut mated_component_ports_to_mech: BTreeSet<(String, String, String, String)> =
        BTreeSet::new();
    let mut mated_board_holes_to_mech: BTreeSet<(String, u32, String)> = BTreeSet::new();
    fn mech_id_of(port: &PortRef) -> Option<&str> {
        match port {
            PortRef::Mechanical { mechanical, .. } => Some(mechanical.as_str()),
            PortRef::FaceFrame {
                body,
                mechanical: true,
                ..
            } => Some(body.as_str()),
            _ => None,
        }
    }
    let mut record_mech_mate = |board_port: &PortRef, mech_id: &str| match board_port {
        PortRef::Component {
            board,
            designator,
            port,
        } => {
            mated_component_ports_to_mech.insert((
                board.clone(),
                designator.to_ascii_uppercase(),
                port.clone(),
                mech_id.to_owned(),
            ));
        }
        PortRef::BoardHole {
            board, feature_id, ..
        } => {
            mated_board_holes_to_mech.insert((board.clone(), feature_id.0, mech_id.to_owned()));
        }
        _ => {}
    };
    for m in &spec.mates {
        if m.suppressed {
            continue;
        }
        if let Some(mid) = mech_id_of(&m.port_a) {
            record_mech_mate(&m.port_b, mid);
        }
        if let Some(mid) = mech_id_of(&m.port_b) {
            record_mech_mate(&m.port_a, mid);
        }
    }

    // F. Solid Enclosure Blocking Connector Opening / Port Keepout (`assembly.enclosure_opening_blocked`).
    for (bid, rb) in &resolved.boards {
        let Some(project) = projects.get(bid).copied() else {
            continue;
        };
        for placed in all_board_ports(project) {
            let Some(keepout) = placed.keepout else {
                continue;
            };
            let (port_ref, self_des, hole_feature_id) = match &placed.owner {
                sparksmith_core::interface::package::PlacedPortOwner::Component {
                    instance,
                    designator,
                } => {
                    let populated = project
                        .instance(*instance)
                        .is_some_and(|inst| completeness::assembly(project, inst).populated());
                    if !populated {
                        continue;
                    }
                    (
                        PortRef::component(bid.clone(), designator.clone(), placed.name.clone()),
                        Some(designator.as_str()),
                        None,
                    )
                }
                sparksmith_core::interface::package::PlacedPortOwner::BoardHole {
                    feature_id,
                    face,
                } => (
                    PortRef::board_hole(bid.clone(), *feature_id, *face),
                    None,
                    Some(feature_id.0),
                ),
                sparksmith_core::interface::package::PlacedPortOwner::Mechanical { .. }
                | sparksmith_core::interface::package::PlacedPortOwner::FaceFrame { .. } => {
                    continue;
                }
            };

            let hx = keepout.aperture_mm[0] * 0.5;
            let hy = keepout.aperture_mm[1] * 0.5;
            let z0 = 0.25;
            let z1 = keepout.reach_mm;
            if hx <= FLUSH_TOL_MM || hy <= FLUSH_TOL_MM || z1 <= z0 + 2.0 * FLUSH_TOL_MM {
                continue;
            }
            let local_box = Aabb3 {
                min: [-hx, -hy, z0],
                max: [hx, hy, z1],
            };

            let (origin, x_ax, y_ax, z_ax) = match resolved.resolve_port(&port_ref, projects) {
                Ok(rp) => (rp.origin_mm, rp.index_axis, rp.normal_axis, rp.mating_axis),
                Err(_) => (
                    rb.transform.apply(placed.origin_mm),
                    rb.transform.apply_vector(placed.index_axis),
                    rb.transform.apply_vector(placed.normal_axis),
                    rb.transform.apply_vector(placed.mating_axis),
                ),
            };

            let port_label = match self_des {
                Some(d) => format!("{bid}:{d}:{}", placed.name),
                None => format!("{bid}:{}", placed.name),
            };

            for mesh in &prepared {
                let mated_to_this_mech = match (self_des, hole_feature_id) {
                    (Some(d), _) => mated_component_ports_to_mech.contains(&(
                        bid.clone(),
                        d.to_ascii_uppercase(),
                        placed.name.clone(),
                        mesh.mechanical_id.clone(),
                    )),
                    (None, Some(fid)) => mated_board_holes_to_mech.contains(&(
                        bid.clone(),
                        fid,
                        mesh.mechanical_id.clone(),
                    )),
                    (None, None) => false,
                };
                if mated_to_this_mech {
                    continue;
                }

                if let Some(hit) =
                    mesh.intersect_oriented_box(origin, x_ax, y_ax, z_ax, &local_box, FLUSH_TOL_MM)
                {
                    let body_label = format_body_label(mesh);
                    findings.push(AssemblyFinding {
                        code: "assembly.enclosure_opening_blocked".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "Connector opening/keepout for '{port_label}' is blocked by solid mechanical body {} at ({:.2}, {:.2}, {:.2}) mm",
                            body_label, hit.at_mm[0], hit.at_mm[1], hit.at_mm[2]
                        ),
                        hint: Some(
                            "Add or align a cutout in the enclosure wall for this connector opening, or move the connector clear of the wall."
                                .into(),
                        ),
                        boards: vec![bid.clone()],
                        interconnect: None,
                        at_mm: Some(hit.at_mm),
                    });
                }
            }
        }
    }

    // G. Optional Mating-Plug + Cable-Overmold vs. Enclosure Collision ERC
    //    (`assembly.mating_plug_enclosure_collision`, opt-in via `options.check_mating_plugs`).
    if options.check_mating_plugs {
        // Track every component port already occupied by an active mate or interconnect
        // so we only test unmated external connector ports for cable-plug clearance.
        let mut occupied_component_ports: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut occupied_components: BTreeSet<(String, String)> = BTreeSet::new();
        let mut mark_port = |p: &PortRef| {
            if let PortRef::Component {
                board,
                designator,
                port,
            } = p
            {
                occupied_component_ports.insert((
                    board.clone(),
                    designator.to_ascii_uppercase(),
                    port.clone(),
                ));
            }
        };
        for m in &spec.mates {
            if m.suppressed {
                continue;
            }
            mark_port(&m.port_a);
            mark_port(&m.port_b);
        }
        for conn in &spec.connections {
            match conn {
                crate::model::AssemblyConnection::FlexInterconnect { port_a, port_b, .. }
                | crate::model::AssemblyConnection::DirectMate { port_a, port_b, .. } => {
                    mark_port(port_a);
                    mark_port(port_b);
                }
                crate::model::AssemblyConnection::CableHarness { wires, .. } => {
                    for w in wires {
                        mark_port(&w.from_port);
                        mark_port(&w.to_port);
                    }
                }
            }
        }
        for ric in resolved_interconnects {
            for ((b1, c1), (b2, c2)) in &ric.mated_connector_pairs {
                occupied_components.insert((b1.clone(), c1.to_ascii_uppercase()));
                occupied_components.insert((b2.clone(), c2.to_ascii_uppercase()));
            }
        }

        for (bid, rb) in &resolved.boards {
            let Some(project) = projects.get(bid).copied() else {
                continue;
            };
            for placed in all_board_ports(project) {
                let sparksmith_core::interface::package::PlacedPortOwner::Component {
                    instance,
                    designator,
                } = &placed.owner
                else {
                    continue;
                };
                let populated = project
                    .instance(*instance)
                    .is_some_and(|inst| completeness::assembly(project, inst).populated());
                if !populated {
                    continue;
                }
                if !is_external_mating_port(placed.external, &placed.interface) {
                    continue;
                }
                let des_upper = designator.to_ascii_uppercase();
                if occupied_component_ports.contains(&(
                    bid.clone(),
                    des_upper.clone(),
                    placed.name.clone(),
                )) || occupied_components.contains(&(bid.clone(), des_upper.clone()))
                {
                    continue;
                }
                let Some(plug) =
                    derive_mating_plug_envelope(&placed.interface, placed.keepout, &placed.name)
                else {
                    continue;
                };

                let port_ref =
                    PortRef::component(bid.clone(), designator.clone(), placed.name.clone());
                let (origin, x_ax, y_ax, z_ax) = match resolved.resolve_port(&port_ref, projects) {
                    Ok(rp) => (rp.origin_mm, rp.index_axis, rp.normal_axis, rp.mating_axis),
                    Err(_) => (
                        rb.transform.apply(placed.origin_mm),
                        rb.transform.apply_vector(placed.index_axis),
                        rb.transform.apply_vector(placed.normal_axis),
                        rb.transform.apply_vector(placed.mating_axis),
                    ),
                };

                for mesh in &prepared {
                    if mated_component_ports_to_mech.contains(&(
                        bid.clone(),
                        des_upper.clone(),
                        placed.name.clone(),
                        mesh.mechanical_id.clone(),
                    )) {
                        continue;
                    }
                    if let Some(hit) = mesh.intersect_oriented_box(
                        origin,
                        x_ax,
                        y_ax,
                        z_ax,
                        &plug.local_box,
                        FLUSH_TOL_MM,
                    ) {
                        let body_label = format_body_label(mesh);
                        findings.push(AssemblyFinding {
                            code: "assembly.mating_plug_enclosure_collision".into(),
                            severity: FindingSeverity::Error,
                            message: format!(
                                "Mating plug collision: {bid}:{designator} port '{}' ({} {:.1}×{:.1}×{:.1} mm) collides with solid mechanical body {} at ({:.2}, {:.2}, {:.2}) mm",
                                placed.name,
                                plug.family_label,
                                plug.width_mm,
                                plug.height_mm,
                                plug.reach_mm,
                                body_label,
                                hit.at_mm[0],
                                hit.at_mm[1],
                                hit.at_mm[2]
                            ),
                            hint: Some(
                                "Widen or recess the enclosure cutout to accept the physical mating plug overmold and cable strain relief, or move the connector closer to the panel wall."
                                    .into(),
                            ),
                            boards: vec![bid.clone()],
                            interconnect: None,
                            at_mm: Some(hit.at_mm),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BoardEntry, BoardSubstrate, LinkedMechanicalRef, TransformSpec};
    use sparksmith_core::Engine;

    #[test]
    fn unavailable_mechanical_emits_error_even_when_meshes_empty() -> Result<(), String> {
        let proj = Engine::demo().map_err(|e| e.to_string())?.project().clone();
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &proj);

        let mut spec = AssemblySpec::new(
            "missing-enclosure-erc",
            vec![BoardEntry {
                id: "main".into(),
                title: None,
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        let mut lm = LinkedMechanicalRef::new("enclosure", "missing.sc");
        lm.name = Some("Outer Shell".into());
        spec.linked_mechanicals.push(lm);

        let mut unavailable = BTreeMap::new();
        unavailable.insert(
            "enclosure".to_owned(),
            "external mechanical file 'missing.sc' was not found".to_owned(),
        );

        let report = check_assembly_with_mechanical_state(
            &spec,
            &projects,
            &AcyclicTreeSolver,
            &[],
            &unavailable,
            AssemblyCheckOptions::default(),
        )?;
        assert!(
            !report.passed(),
            "assembly ERC must fail when a linked mechanical design cannot be loaded"
        );
        let finding = report
            .findings
            .iter()
            .find(|f| f.code == "assembly.geometry_unavailable")
            .ok_or_else(|| {
                format!(
                    "expected assembly.geometry_unavailable, got {:?}",
                    report.findings
                )
            })?;
        assert_eq!(finding.severity, FindingSeverity::Error);
        assert!(
            finding.message.contains("Outer Shell (enclosure)"),
            "unexpected message: {}",
            finding.message
        );
        assert!(
            finding.message.contains("missing.sc"),
            "expected failure detail in message: {}",
            finding.message
        );
        Ok(())
    }

    #[test]
    fn empty_unavailable_mechanicals_emits_no_geometry_unavailable_finding() -> Result<(), String> {
        let proj = Engine::demo().map_err(|e| e.to_string())?.project().clone();
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &proj);

        let spec = AssemblySpec::new(
            "clean-no-mechanical",
            vec![BoardEntry {
                id: "main".into(),
                title: None,
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );

        let report = check_assembly_with_mechanical_state(
            &spec,
            &projects,
            &AcyclicTreeSolver,
            &[],
            &BTreeMap::new(),
            AssemblyCheckOptions::default(),
        )?;
        assert!(report.passed());
        assert!(!report.has_code("assembly.geometry_unavailable"));
        Ok(())
    }
}
