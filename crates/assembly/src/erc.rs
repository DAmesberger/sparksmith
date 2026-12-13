//! Cross-board electrical connectivity, ERC, and 3D mechanical collision /
//! clearance verification for multi-board assemblies.
use crate::ffc::{FfcPinOrder, ResolvedFfc};
use crate::harness::ResolvedHarness;
use crate::mates::{Aabb3, ResolvedAssembly};
use crate::model::{AssemblySpec, Interconnect, MateConstraint, PinMapMode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::completeness;
use sparksmith_core::geometry::Point3;
use sparksmith_core::ids::Endpoint;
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

/// Run full parametric mate solving, FFC/harness resolution, cross-board
/// electrical connectivity & ERC, and 3D bounding-volume collision/clearance
/// checks on an assembly.
pub fn check_assembly(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
) -> Result<AssemblyCheckReport, String> {
    let resolved = ResolvedAssembly::solve(spec, projects)?;
    let mut findings: Vec<AssemblyFinding> = Vec::new();
    let mut resolved_ffcs: Vec<ResolvedFfc> = Vec::new();
    let mut resolved_harnesses: Vec<ResolvedHarness> = Vec::new();

    // Union-Find over `(board_id, net_name)` nodes.
    let mut uf = NetUnionFind::default();
    // Keep track of which interconnects merged which nodes.
    let mut edge_links: Vec<(usize, usize, String)> = Vec::new();

    for ic in &spec.interconnects {
        match ic {
            Interconnect::BoardToBoard(link) => {
                let Some(pins_a) = connector_pins(
                    projects,
                    &link.board_a,
                    &link.connector_a,
                    &link.id,
                    &mut findings,
                ) else {
                    continue;
                };
                let Some(pins_b) = connector_pins(
                    projects,
                    &link.board_b,
                    &link.connector_b,
                    &link.id,
                    &mut findings,
                ) else {
                    continue;
                };

                let pairs = resolve_b2b_pairs(
                    &link.id,
                    &link.board_a,
                    &link.connector_a,
                    &pins_a,
                    &link.board_b,
                    &link.connector_b,
                    &pins_b,
                    &link.pin_map,
                    &mut findings,
                );

                let mut signal_count = 0usize;
                let mut ground_linked = false;
                for (pa, pb) in pairs {
                    let net_a = pins_a.net_of(&pa);
                    let net_b = pins_b.net_of(&pb);
                    match (net_a, net_b) {
                        (Some(na), Some(nb)) => {
                            let da = classify_net_name(&na);
                            let db = classify_net_name(&nb);
                            if da == NetDomain::Ground && db == NetDomain::Ground {
                                ground_linked = true;
                            } else if da == NetDomain::Signal || db == NetDomain::Signal {
                                signal_count += 1;
                            }
                            let ia = uf.intern(&link.board_a, &na);
                            let ib = uf.intern(&link.board_b, &nb);
                            uf.union(ia, ib);
                            edge_links.push((ia, ib, link.id.clone()));
                        }
                        (Some(na), None) => {
                            findings.push(AssemblyFinding {
                                code: "assembly.unconnected_pin".into(),
                                severity: FindingSeverity::Warning,
                                message: format!(
                                    "Board-to-board '{}' connects {}:{} pin {} (net '{}') to unconnected {}:{} pin {}",
                                    link.id, link.board_a, link.connector_a, pa, na, link.board_b, link.connector_b, pb
                                ),
                                hint: Some("Verify intended no-connect or route the mating pin on the target board.".into()),
                                boards: vec![link.board_a.clone(), link.board_b.clone()],
                                interconnect: Some(link.id.clone()),
                                at_mm: None,
                            });
                        }
                        (None, Some(nb)) => {
                            findings.push(AssemblyFinding {
                                code: "assembly.unconnected_pin".into(),
                                severity: FindingSeverity::Warning,
                                message: format!(
                                    "Board-to-board '{}' connects unconnected {}:{} pin {} to {}:{} pin {} (net '{}')",
                                    link.id, link.board_a, link.connector_a, pa, link.board_b, link.connector_b, pb, nb
                                ),
                                hint: Some("Verify intended no-connect or route the mating pin on the source board.".into()),
                                boards: vec![link.board_a.clone(), link.board_b.clone()],
                                interconnect: Some(link.id.clone()),
                                at_mm: None,
                            });
                        }
                        (None, None) => {}
                    }
                }

                if !link.isolated && signal_count > 0 && !ground_linked {
                    findings.push(AssemblyFinding {
                        code: "assembly.missing_return_path".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "Interconnect '{}' ({}:{} <-> {}:{}) carries {signal_count} signal net(s) with no GND return path",
                            link.id, link.board_a, link.connector_a, link.board_b, link.connector_b
                        ),
                        hint: Some("Assign at least one pin pair on this interconnect to GND/VSS for signal return current.".into()),
                        boards: vec![link.board_a.clone(), link.board_b.clone()],
                        interconnect: Some(link.id.clone()),
                        at_mm: None,
                    });
                }
            }

            Interconnect::FfcRibbon(link) => {
                let res = ResolvedFfc::resolve(link, &resolved, projects)?;

                // 1. Check bend radius violation.
                if let Some(eff_r) = res.effective_bend_radius_mm
                    && eff_r < res.min_bend_radius_mm - 1e-4
                {
                    findings.push(AssemblyFinding {
                        code: "assembly.ffc_bend_radius_violation".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "FFC '{}' effective bend radius {:.2} mm is below minimum {:.2} mm ({:?})",
                            link.id, eff_r, res.min_bend_radius_mm, res.fold_topology
                        ),
                        hint: Some(format!(
                            "Increase board spacing / Z-offset so bend radius >= {:.2} mm or select a thinner, more flexible FPC.",
                            res.min_bend_radius_mm
                        )),
                        boards: vec![link.board_a.clone(), link.board_b.clone()],
                        interconnect: Some(link.id.clone()),
                        at_mm: None,
                    });
                }

                // 2. Check nominal length vs geometric minimum required length.
                if let Some(nom) = link.nominal_length_nm
                    && nom.to_mm_f64() < res.min_required_length_mm - 1e-4
                {
                    findings.push(AssemblyFinding {
                        code: "assembly.ffc_length_insufficient".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "FFC '{}' nominal length {:.2} mm is shorter than minimum required {:.2} mm",
                            link.id,
                            nom.to_mm_f64(),
                            res.min_required_length_mm
                        ),
                        hint: Some(format!(
                            "Increase nominal_length_nm to at least {:.1} mm.",
                            res.min_required_length_mm.ceil()
                        )),
                        boards: vec![link.board_a.clone(), link.board_b.clone()],
                        interconnect: Some(link.id.clone()),
                        at_mm: None,
                    });
                }

                // 3. Check FFC pin reversal (`pin 1 <-> pin N`).
                if res.pin_order == FfcPinOrder::Flipped && link.expect_pin1_to_pin1 {
                    findings.push(AssemblyFinding {
                        code: "assembly.ffc_pin_reversal".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "FFC '{}' ({}:{} {:?} -> {}:{} {:?}, {:?}) reverses pin order (pin 1 <-> pin {}): {}",
                            link.id,
                            link.board_a,
                            link.connector_a,
                            link.contact_side_a,
                            link.board_b,
                            link.connector_b,
                            link.contact_side_b,
                            link.cable_type,
                            link.pin_count,
                            res.explanation
                        ),
                        hint: Some(
                            "Switch cable_type between same_side_type_a and opposite_side_type_d, or change one connector between top_contact and bottom_contact."
                                .into(),
                        ),
                        boards: vec![link.board_a.clone(), link.board_b.clone()],
                        interconnect: Some(link.id.clone()),
                        at_mm: None,
                    });
                }

                // 4. Pin count & electrical net mapping across the resolved FFC pins.
                let pins_a = connector_pins(
                    projects,
                    &link.board_a,
                    &link.connector_a,
                    &link.id,
                    &mut findings,
                );
                let pins_b = connector_pins(
                    projects,
                    &link.board_b,
                    &link.connector_b,
                    &link.id,
                    &mut findings,
                );

                if let (Some(pa), Some(pb)) = (pins_a, pins_b) {
                    if pa.count() != link.pin_count as usize
                        || pb.count() != link.pin_count as usize
                    {
                        findings.push(AssemblyFinding {
                            code: "assembly.pin_count_mismatch".into(),
                            severity: FindingSeverity::Error,
                            message: format!(
                                "FFC '{}' specifies {} pins, but {}:{} has {} and {}:{} has {}",
                                link.id,
                                link.pin_count,
                                link.board_a,
                                link.connector_a,
                                pa.count(),
                                link.board_b,
                                link.connector_b,
                                pb.count()
                            ),
                            hint: Some(
                                "Match FFC pin_count and both ZIF connector footprints.".into(),
                            ),
                            boards: vec![link.board_a.clone(), link.board_b.clone()],
                            interconnect: Some(link.id.clone()),
                            at_mm: None,
                        });
                    }

                    let mut signal_count = 0usize;
                    let mut ground_linked = false;
                    for &(pin_a, pin_b) in &res.pin_pairs {
                        let key_a = pin_a.to_string();
                        let key_b = pin_b.to_string();
                        let net_a = pa.net_of(&key_a);
                        let net_b = pb.net_of(&key_b);
                        match (net_a, net_b) {
                            (Some(na), Some(nb)) => {
                                let da = classify_net_name(&na);
                                let db = classify_net_name(&nb);
                                if da == NetDomain::Ground && db == NetDomain::Ground {
                                    ground_linked = true;
                                } else if da == NetDomain::Signal || db == NetDomain::Signal {
                                    signal_count += 1;
                                }
                                let ia = uf.intern(&link.board_a, &na);
                                let ib = uf.intern(&link.board_b, &nb);
                                uf.union(ia, ib);
                                edge_links.push((ia, ib, link.id.clone()));
                            }
                            (Some(na), None) => {
                                findings.push(AssemblyFinding {
                                    code: "assembly.unconnected_pin".into(),
                                    severity: FindingSeverity::Warning,
                                    message: format!(
                                        "FFC '{}' pin {} ({}:{} net '{}') maps to unconnected pin {} on {}:{}",
                                        link.id, pin_a, link.board_a, link.connector_a, na, pin_b, link.board_b, link.connector_b
                                    ),
                                    hint: None,
                                    boards: vec![link.board_a.clone(), link.board_b.clone()],
                                    interconnect: Some(link.id.clone()),
                                    at_mm: None,
                                });
                            }
                            (None, Some(nb)) => {
                                findings.push(AssemblyFinding {
                                    code: "assembly.unconnected_pin".into(),
                                    severity: FindingSeverity::Warning,
                                    message: format!(
                                        "FFC '{}' unconnected pin {} on {}:{} maps to pin {} ({}:{} net '{}')",
                                        link.id, pin_a, link.board_a, link.connector_a, pin_b, link.board_b, link.connector_b, nb
                                    ),
                                    hint: None,
                                    boards: vec![link.board_a.clone(), link.board_b.clone()],
                                    interconnect: Some(link.id.clone()),
                                    at_mm: None,
                                });
                            }
                            (None, None) => {}
                        }
                    }

                    if !link.isolated && signal_count > 0 && !ground_linked {
                        findings.push(AssemblyFinding {
                            code: "assembly.missing_return_path".into(),
                            severity: FindingSeverity::Error,
                            message: format!(
                                "FFC '{}' ({}:{} <-> {}:{}) carries {signal_count} signal net(s) with no GND return path",
                                link.id, link.board_a, link.connector_a, link.board_b, link.connector_b
                            ),
                            hint: Some("Add at least one GND conductor in the FFC pinout for signal return current.".into()),
                            boards: vec![link.board_a.clone(), link.board_b.clone()],
                            interconnect: Some(link.id.clone()),
                            at_mm: None,
                        });
                    }
                }

                resolved_ffcs.push(res);
            }

            Interconnect::WireHarness(link) => {
                let res = ResolvedHarness::resolve(link, &resolved, projects)?;
                let mut signal_count = 0usize;
                let mut ground_linked = false;
                let mut touched_boards: BTreeSet<String> = BTreeSet::new();

                for w in &link.wires {
                    touched_boards.insert(w.from_board.clone());
                    touched_boards.insert(w.to_board.clone());
                    let pins_a = connector_pins(
                        projects,
                        &w.from_board,
                        &w.from_connector,
                        &link.id,
                        &mut findings,
                    );
                    let pins_b = connector_pins(
                        projects,
                        &w.to_board,
                        &w.to_connector,
                        &link.id,
                        &mut findings,
                    );
                    let (Some(pa), Some(pb)) = (pins_a, pins_b) else {
                        continue;
                    };
                    if !pa.has_pin(&w.from_pin) {
                        findings.push(AssemblyFinding {
                            code: "assembly.pin_count_mismatch".into(),
                            severity: FindingSeverity::Error,
                            message: format!(
                                "Harness '{}' wire '{}' references missing pin '{}' on {}:{}",
                                link.id, w.wire_id, w.from_pin, w.from_board, w.from_connector
                            ),
                            hint: None,
                            boards: vec![w.from_board.clone()],
                            interconnect: Some(link.id.clone()),
                            at_mm: None,
                        });
                        continue;
                    }
                    if !pb.has_pin(&w.to_pin) {
                        findings.push(AssemblyFinding {
                            code: "assembly.pin_count_mismatch".into(),
                            severity: FindingSeverity::Error,
                            message: format!(
                                "Harness '{}' wire '{}' references missing pin '{}' on {}:{}",
                                link.id, w.wire_id, w.to_pin, w.to_board, w.to_connector
                            ),
                            hint: None,
                            boards: vec![w.to_board.clone()],
                            interconnect: Some(link.id.clone()),
                            at_mm: None,
                        });
                        continue;
                    }
                    match (pa.net_of(&w.from_pin), pb.net_of(&w.to_pin)) {
                        (Some(na), Some(nb)) => {
                            let da = classify_net_name(&na);
                            let db = classify_net_name(&nb);
                            if da == NetDomain::Ground && db == NetDomain::Ground {
                                ground_linked = true;
                            } else if da == NetDomain::Signal || db == NetDomain::Signal {
                                signal_count += 1;
                            }
                            let ia = uf.intern(&w.from_board, &na);
                            let ib = uf.intern(&w.to_board, &nb);
                            uf.union(ia, ib);
                            edge_links.push((ia, ib, link.id.clone()));
                        }
                        (Some(na), None) => {
                            findings.push(AssemblyFinding {
                                code: "assembly.unconnected_pin".into(),
                                severity: FindingSeverity::Warning,
                                message: format!(
                                    "Harness '{}' wire '{}' connects {}:{} pin {} (net '{}') to unconnected {}:{} pin {}",
                                    link.id, w.wire_id, w.from_board, w.from_connector, w.from_pin, na, w.to_board, w.to_connector, w.to_pin
                                ),
                                hint: None,
                                boards: vec![w.from_board.clone(), w.to_board.clone()],
                                interconnect: Some(link.id.clone()),
                                at_mm: None,
                            });
                        }
                        (None, Some(nb)) => {
                            findings.push(AssemblyFinding {
                                code: "assembly.unconnected_pin".into(),
                                severity: FindingSeverity::Warning,
                                message: format!(
                                    "Harness '{}' wire '{}' connects unconnected {}:{} pin {} to {}:{} pin {} (net '{}')",
                                    link.id, w.wire_id, w.from_board, w.from_connector, w.from_pin, w.to_board, w.to_connector, w.to_pin, nb
                                ),
                                hint: None,
                                boards: vec![w.from_board.clone(), w.to_board.clone()],
                                interconnect: Some(link.id.clone()),
                                at_mm: None,
                            });
                        }
                        (None, None) => {}
                    }
                }

                if !link.isolated && signal_count > 0 && !ground_linked {
                    findings.push(AssemblyFinding {
                        code: "assembly.missing_return_path".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "Wire harness '{}' carries {signal_count} signal net(s) with no GND return wire",
                            link.id
                        ),
                        hint: Some("Add a ground return wire to this harness.".into()),
                        boards: touched_boards.into_iter().collect(),
                        interconnect: Some(link.id.clone()),
                        at_mm: None,
                    });
                }

                resolved_harnesses.push(res);
            }
        }
    }

    // Build merged cross-board nets and check voltage-domain mismatches & PWR-GND shorts!
    let cross_board_nets = build_cross_board_nets(&mut uf, &edge_links);
    check_merged_net_domains(&cross_board_nets, &mut findings);

    // Run 3D bounding-volume collision & clearance checks between boards and bodies!
    let min_clearance_mm = spec
        .min_clearance_nm
        .map_or(DEFAULT_MIN_CLEARANCE_MM, |c| c.to_mm_f64());
    check_3d_collisions_and_clearance(spec, &resolved, projects, min_clearance_mm, &mut findings);

    Ok(AssemblyCheckReport {
        assembly_name: spec.name.clone(),
        board_count: spec.boards.len(),
        interconnect_count: spec.interconnects.len(),
        cross_board_nets,
        resolved_ffcs,
        resolved_harnesses,
        findings,
    })
}

// ---------------------------------------------------------------------------
// Connector pin lookup & Union-Find net graph
// ---------------------------------------------------------------------------

struct ConnectorPins {
    /// Ordered pin keys (1-based index strings or terminal names) -> optional net name.
    ordered: Vec<(String, Option<String>)>,
    /// Case-insensitive lookup by pin number/name OR 1-based position string.
    by_key: BTreeMap<String, Option<String>>,
}

impl ConnectorPins {
    fn count(&self) -> usize {
        self.ordered.len()
    }

    fn has_pin(&self, key: &str) -> bool {
        self.by_key.contains_key(&key.to_ascii_uppercase())
    }

    fn net_of(&self, key: &str) -> Option<String> {
        self.by_key
            .get(&key.to_ascii_uppercase())
            .and_then(|o| o.clone())
    }
}

fn connector_pins(
    projects: &BTreeMap<String, &Project>,
    board_id: &str,
    designator: &str,
    ic_id: &str,
    findings: &mut Vec<AssemblyFinding>,
) -> Option<ConnectorPins> {
    let project = projects.get(board_id).copied()?;
    let Some(inst) = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(designator))
    else {
        findings.push(AssemblyFinding {
            code: "assembly.missing_connector".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "Interconnect '{ic_id}' references connector '{designator}' not found on board '{board_id}'"
            ),
            hint: None,
            boards: vec![board_id.to_owned()],
            interconnect: Some(ic_id.to_owned()),
            at_mm: None,
        });
        return None;
    };
    let comp = project.library.component(inst.component)?;
    let mut ordered = Vec::new();
    let mut by_key: BTreeMap<String, Option<String>> = BTreeMap::new();

    for (idx, term) in comp
        .definition
        .terminals
        .iter()
        .filter(|t| t.is_electrical())
        .enumerate()
    {
        let ep = Endpoint {
            instance: inst.id,
            terminal: term.id,
        };
        let net_name = project
            .net_of(ep)
            .filter(|n| n.terminals.len() >= 2 || !n.name.is_empty())
            .map(|n| n.name.clone());
        let pos_key = (idx + 1).to_string();
        ordered.push((pos_key.clone(), net_name.clone()));
        by_key.insert(pos_key, net_name.clone());
        by_key.insert(term.name.to_ascii_uppercase(), net_name);
    }
    Some(ConnectorPins { ordered, by_key })
}

#[allow(clippy::too_many_arguments)]
fn resolve_b2b_pairs(
    ic_id: &str,
    board_a: &str,
    conn_a: &str,
    pins_a: &ConnectorPins,
    board_b: &str,
    conn_b: &str,
    pins_b: &ConnectorPins,
    mode: &PinMapMode,
    findings: &mut Vec<AssemblyFinding>,
) -> Vec<(String, String)> {
    match mode {
        PinMapMode::OneToOne => {
            if pins_a.count() != pins_b.count() {
                findings.push(AssemblyFinding {
                    code: "assembly.pin_count_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Board-to-board '{}' mates {}:{} ({} pins) with {}:{} ({} pins)",
                        ic_id,
                        board_a,
                        conn_a,
                        pins_a.count(),
                        board_b,
                        conn_b,
                        pins_b.count()
                    ),
                    hint: Some(
                        "Use connectors with matching pin counts or provide an explicit pin_map."
                            .into(),
                    ),
                    boards: vec![board_a.to_owned(), board_b.to_owned()],
                    interconnect: Some(ic_id.to_owned()),
                    at_mm: None,
                });
            }
            let n = pins_a.count().min(pins_b.count());
            (1..=n).map(|i| (i.to_string(), i.to_string())).collect()
        }
        PinMapMode::Reversed => {
            if pins_a.count() != pins_b.count() {
                findings.push(AssemblyFinding {
                    code: "assembly.pin_count_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Board-to-board '{}' mates {}:{} ({} pins) with {}:{} ({} pins)",
                        ic_id,
                        board_a,
                        conn_a,
                        pins_a.count(),
                        board_b,
                        conn_b,
                        pins_b.count()
                    ),
                    hint: None,
                    boards: vec![board_a.to_owned(), board_b.to_owned()],
                    interconnect: Some(ic_id.to_owned()),
                    at_mm: None,
                });
            }
            let n = pins_a.count().min(pins_b.count());
            (1..=n)
                .map(|i| (i.to_string(), (n + 1 - i).to_string()))
                .collect()
        }
        PinMapMode::Explicit(pairs) => {
            let mut out = Vec::new();
            for (pa, pb) in pairs {
                if !pins_a.has_pin(pa) {
                    findings.push(AssemblyFinding {
                        code: "assembly.pin_count_mismatch".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "Board-to-board '{}' explicit pin '{pa}' not found on {board_a}:{conn_a}",
                            ic_id
                        ),
                        hint: None,
                        boards: vec![board_a.to_owned()],
                        interconnect: Some(ic_id.to_owned()),
                        at_mm: None,
                    });
                    continue;
                }
                if !pins_b.has_pin(pb) {
                    findings.push(AssemblyFinding {
                        code: "assembly.pin_count_mismatch".into(),
                        severity: FindingSeverity::Error,
                        message: format!(
                            "Board-to-board '{}' explicit pin '{pb}' not found on {board_b}:{conn_b}",
                            ic_id
                        ),
                        hint: None,
                        boards: vec![board_b.to_owned()],
                        interconnect: Some(ic_id.to_owned()),
                        at_mm: None,
                    });
                    continue;
                }
                out.push((pa.clone(), pb.clone()));
            }
            out
        }
    }
}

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
    for ic in &spec.interconnects {
        if let Interconnect::BoardToBoard(l) = ic {
            register_mate(&l.board_a, &l.connector_a, &l.board_b, &l.connector_b);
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

    // Check optional linked mechanical design keep-in envelope.
    if let Some(lm) = &spec.linked_mechanical
        && let Some([lo_nm, hi_nm]) = lm.inner_bounds_nm
    {
        let keep_in = Aabb3 {
            min: [
                lo_nm[0].to_mm_f64(),
                lo_nm[1].to_mm_f64(),
                lo_nm[2].to_mm_f64(),
            ],
            max: [
                hi_nm[0].to_mm_f64(),
                hi_nm[1].to_mm_f64(),
                hi_nm[2].to_mm_f64(),
            ],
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
                        "{} extends outside linked mechanical design '{}' keep-in bounds",
                        vol.label,
                        lm.name.as_deref().unwrap_or(lm.design_path.as_str())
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
