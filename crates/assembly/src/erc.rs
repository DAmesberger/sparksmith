//! Cross-board electrical connectivity, ERC, and 3D mechanical collision /
//! clearance verification for multi-board assemblies.
use crate::ffc::ResolvedFfc;
use crate::flex::validate_flex_board_with_stackup;
use crate::harness::ResolvedHarness;
use crate::interconnect::{
    ConnectorPins, ResolvedInterconnect, connector_pins_silent, resolve_all_interconnects,
};
use crate::mates::{Aabb3, ResolvedAssembly};
use crate::model::{AssemblySpec, MateConstraint};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::completeness;
use sparksmith_core::geometry::Point3;
use sparksmith_core::instances;
use sparksmith_core::layout;
use sparksmith_core::library::PackageModel;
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

/// One resolved electrical net spanning one or more boards in the assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrossBoardNet {
    pub canonical_name: String,
    pub members: Vec<BoardNetMember>,
    pub via_interconnects: Vec<String>,
}

/// Complete cross-board electrical & 3D mechanical verification report.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyCheckReport {
    pub assembly_name: String,
    pub board_count: usize,
    pub interconnect_count: usize,
    pub cross_board_nets: Vec<CrossBoardNet>,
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

/// Run full parametric mate solving, flex/rigid-flex validation, unified
/// interconnect resolution, cross-board electrical connectivity & ERC, and 3D
/// bounding-volume collision/clearance checks on an assembly.
pub fn check_assembly(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
) -> Result<AssemblyCheckReport, String> {
    let resolved = ResolvedAssembly::solve(spec, projects)?;
    let mut findings: Vec<AssemblyFinding> = Vec::new();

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

    // 2. Resolve every interconnect uniformly through `InterconnectModel`.
    let resolved_interconnects = resolve_all_interconnects(spec, &resolved, projects)?;

    // Union-Find over `(board_id, net_name)` nodes.
    let mut uf = NetUnionFind::default();
    let mut edge_links: Vec<(usize, usize, String)> = Vec::new();
    let mut pin_cache: BTreeMap<(String, String), Option<ConnectorPins>> = BTreeMap::new();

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
                    let ia = uf.intern(&edge.from_board, &na);
                    let ib = uf.intern(&edge.to_board, &nb);
                    uf.union(ia, ib);
                    edge_links.push((ia, ib, ric.id.clone()));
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
                    "Assign at least one conductor/pin pair on this interconnect to GND/VSS for signal return current."
                        .into(),
                ),
                boards: touched_boards.into_iter().collect(),
                interconnect: Some(ric.id.clone()),
                at_mm: None,
            });
        }
    }

    // 3. Build merged cross-board nets and check voltage-domain mismatches & PWR-GND shorts.
    let cross_board_nets = build_cross_board_nets(&mut uf, &edge_links);
    check_merged_net_domains(&cross_board_nets, &mut findings);

    // 4. Run 3D bounding-volume collision & clearance checks between boards and bodies.
    let min_clearance_mm = spec
        .min_clearance_nm
        .map_or(DEFAULT_MIN_CLEARANCE_MM, |c| c.to_mm_f64());
    check_3d_collisions_and_clearance(
        spec,
        &resolved,
        &resolved_interconnects,
        projects,
        min_clearance_mm,
        &mut findings,
    );

    let resolved_ffcs: Vec<ResolvedFfc> = resolved_interconnects
        .iter()
        .filter_map(|r| r.ffc_detail.clone())
        .collect();
    let resolved_harnesses: Vec<ResolvedHarness> = resolved_interconnects
        .iter()
        .filter_map(|r| r.harness_detail.clone())
        .collect();

    Ok(AssemblyCheckReport {
        assembly_name: spec.name.clone(),
        board_count: spec.boards.len(),
        interconnect_count: spec.interconnects.len(),
        cross_board_nets,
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
    edges: &[(usize, usize, String)],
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
    for (a, _, ic) in edges {
        let root = uf.find(*a);
        ics_by_root.entry(root).or_default().insert(ic.clone());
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
        out.push(CrossBoardNet {
            canonical_name,
            members: members_vec,
            via_interconnects,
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
    // Split on separators `_`, `-`, `/`, `+`, ` ` to inspect tokens.
    let tokens: Vec<&str> = upper
        .split(['_', '-', '/', ' ', '+'])
        .filter(|t| !t.is_empty())
        .collect();

    // 1. Ground detection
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

    // 2. Well-known voltage-encoded rails (e.g. VBUS = 5V, 3V3 = 3300 mV, 5V0 = 5000 mV, 3.3V = 3300 mV).
    if tokens.contains(&"VBUS") || upper == "VBUS" || upper.starts_with("VBUS_") {
        return NetDomain::PowerMv(5000);
    }
    for tok in &tokens {
        if let Some(mv) = parse_voltage_token_mv(tok) {
            return NetDomain::PowerMv(mv);
        }
    }

    // 3. Generic named power rails (VCC, VDD, VBAT, VIN, AVDD, DVDD).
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
    // Pattern A: `3V3`, `1V8`, `5V0`, `12V0`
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
        // Pattern B: `3.3V`, `1.8V`, `5.0V`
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

        // 1. Power shorted to Ground across boards!
        if has_gnd && (!power_mvs.is_empty() || !power_named.is_empty()) {
            let mut pwr_labels: Vec<String> = power_mvs.values().flatten().cloned().collect();
            pwr_labels.extend(power_named.iter().cloned());
            findings.push(AssemblyFinding {
                code: "assembly.power_ground_short".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "Power rail(s) [{}] shorted to ground [{}] across interconnect(s) [{}]",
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

        // 2. Distinct voltage domains merged across boards (e.g. 3V3 <-> 5V)!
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
                        "Voltage-domain mismatch across interconnect(s) [{}]: {} are tied together",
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
// 3D board & component bounding-volume collision & clearance checks
// ---------------------------------------------------------------------------

struct BodyVolume {
    board_id: String,
    designator: Option<String>,
    label: String,
    aabb: Aabb3,
}

fn check_3d_collisions_and_clearance(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    resolved_interconnects: &[ResolvedInterconnect],
    projects: &BTreeMap<String, &Project>,
    min_clearance_mm: f64,
    findings: &mut Vec<AssemblyFinding>,
) {
    // Collect mated connector pairs so intentionally mated headers don't report
    // false-positive collisions with each other.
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
    for b in &spec.boards {
        if let crate::model::BoardPlacement::Mate(mate) = &b.placement {
            match mate {
                MateConstraint::StackedBoardToBoard {
                    parent_board,
                    parent_connector,
                    child_connector,
                    ..
                }
                | MateConstraint::RightAngle {
                    parent_board,
                    parent_connector,
                    child_connector,
                    ..
                } => register_mate(parent_board, parent_connector, &b.id, child_connector),
                MateConstraint::MountingBossOffset { .. } => {}
            }
        }
    }
    for ric in resolved_interconnects {
        for ((b1, c1), (b2, c2)) in &ric.mated_connector_pairs {
            register_mate(b1, c1, b2, c2);
        }
    }

    let is_mated = |a: &BodyVolume, b: &BodyVolume| -> bool {
        let (Some(da), Some(db)) = (&a.designator, &b.designator) else {
            return false;
        };
        let k1 = (a.board_id.clone(), da.to_ascii_uppercase());
        let k2 = (b.board_id.clone(), db.to_ascii_uppercase());
        if k1 <= k2 {
            mated_pairs.contains(&(k1, k2))
        } else {
            mated_pairs.contains(&(k2, k1))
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

    // Check every cross-board pair of 3D volumes.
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
                    hint: Some("Increase board stack height / standoff clearance or relocate colliding parts.".into()),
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

    // Check all linked mechanical design keep-in envelopes.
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
                    hint: Some("Adjust board placement or component height to fit within the linked mechanical design.".into()),
                    boards: vec![vol.board_id.clone()],
                    interconnect: None,
                    at_mm: Some(vol.aabb.center()),
                });
            }
        }
    }
}
