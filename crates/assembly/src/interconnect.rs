//! Unified [`InterconnectModel`] abstraction and [`ResolvedInterconnect`] payload
//! for v2 [`AssemblyConnection`]s (`DirectMate`, `FlexInterconnect`, `CableHarness`).
use crate::bom::{BomItemKind, UnifiedBomRow};
use crate::compat::{
    CompatibilityMode, DEFAULT_CONTACT_MATCH_TOLERANCE_MM, check_placed_port_compatibility,
    match_contacts_by_geometry,
};
use crate::erc::{AssemblyFinding, FindingSeverity};
use crate::ffc::{FfcFoldTopology, FfcPinOrder, FlexInterconnectInput, ResolvedFfc};
use crate::flex::build_flex_stiffener_meshes;
use crate::harness::{CableHarnessInput, ResolvedHarness};
use crate::mates::{ResolvedAssembly, ResolvedPort};
use crate::mesh::{
    AssemblyConductorRef, AssemblyMeshPart, build_direct_mate_contact_proxies,
    build_ffc_ribbon_meshes, build_wire_harness_meshes, cross3, dot3, len3, sub3,
    wire_outer_radius_mm,
};
use crate::model::{
    AssemblyConnection, AssemblySpec, ConductorKind, FfcCableType, PinMapMode, PortRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::{Point3, Transform3};
use sparksmith_core::ids::Endpoint;
use sparksmith_core::library::port::ContactSide;
use sparksmith_core::model::Project;
use sparksmith_core::units::Angle;
use std::collections::BTreeMap;

/// Shared read-only context passed into [`InterconnectModel::resolve`].
pub struct InterconnectContext<'a> {
    pub spec: &'a AssemblySpec,
    pub assembly: &'a ResolvedAssembly,
    pub projects: &'a BTreeMap<String, &'a Project>,
}

/// One resolved pin-to-pin electrical connection edge spanning two board ports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElectricalPinEdge {
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub conductor: AssemblyConductorRef,
    pub label: String,
}

/// One swept 3D capsule/ribbon segment outside the legal connector seating zone,
/// tested against all board substrates and component AABBs in 3D collision ERC.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InterconnectSweepSegment {
    pub start_mm: Point3,
    pub end_mm: Point3,
    /// Half-width / effective sweep clearance radius (mm).
    pub radius_mm: f64,
    /// Mated connector bodies `(board_id, designator)` that this interconnect
    /// legally seats into and should not collide with inside the seating zone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mated_connectors: Vec<(String, String)>,
    /// Human-readable segment label (e.g. `"ffc_main"`, `"harness_1:W1"`).
    pub label: String,
}

/// Single typed interconnect-specific resolved payload carried on [`ResolvedInterconnect`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedInterconnectDetail {
    DirectMate,
    FlexInterconnect(Box<ResolvedFfc>),
    CableHarness(Box<ResolvedHarness>),
}

/// Uniform resolved output produced by any [`InterconnectModel`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedInterconnect {
    pub id: String,
    pub kind_label: String,
    pub isolated: bool,
    pub electrical_edges: Vec<ElectricalPinEdge>,
    pub mechanical_findings: Vec<AssemblyFinding>,
    pub bom_items: Vec<UnifiedBomRow>,
    pub mesh_parts: Vec<AssemblyMeshPart>,
    /// Free-span swept segments outside legal connector engagement zones for 3D collision ERC.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collision_sweeps: Vec<InterconnectSweepSegment>,
    /// Concise single-line engineering summary for inspector UIs.
    #[serde(default)]
    pub summary: String,
    /// Structured detail lines (e.g. contact-side fold notes or per-wire schedule).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detail_lines: Vec<String>,
    /// Mated connector pairs `((board_a, conn_a), (board_b, conn_b))` excluded from
    /// cross-board 3D collision false positives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mated_connector_pairs: Vec<((String, String), (String, String))>,
    /// One typed interconnect-specific detail payload.
    pub detail: ResolvedInterconnectDetail,
}

impl ResolvedInterconnect {
    pub fn ffc(&self) -> Option<&ResolvedFfc> {
        match &self.detail {
            ResolvedInterconnectDetail::FlexInterconnect(ffc) => Some(ffc),
            _ => None,
        }
    }

    pub fn harness(&self) -> Option<&ResolvedHarness> {
        match &self.detail {
            ResolvedInterconnectDetail::CableHarness(harness) => Some(harness),
            _ => None,
        }
    }
}

/// Uniform resolution trait implemented by every v2 connection model.
pub trait InterconnectModel {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String>;
}

impl InterconnectModel for AssemblyConnection {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String> {
        match self {
            Self::DirectMate {
                id,
                port_a,
                port_b,
                pin_map,
                isolated,
            } => resolve_direct_mate(id, port_a, port_b, pin_map, *isolated, ctx),
            Self::FlexInterconnect {
                id,
                port_a,
                port_b,
                cable_type,
                thickness_nm,
                min_bend_radius_nm,
                nominal_length_nm,
                slack_nm,
                waypoints_nm,
                part_number,
                expect_pin1_to_pin1,
                isolated,
            } => resolve_flex_interconnect(
                id,
                port_a,
                port_b,
                *cable_type,
                *thickness_nm,
                *min_bend_radius_nm,
                *nominal_length_nm,
                *slack_nm,
                waypoints_nm,
                part_number.as_deref(),
                *expect_pin1_to_pin1,
                *isolated,
                ctx,
            ),
            Self::CableHarness {
                id,
                name,
                wires,
                waypoints_nm,
                extra_termination_length_nm,
                sleeve,
                isolated,
            } => resolve_cable_harness(
                id,
                name,
                wires,
                waypoints_nm,
                *extra_termination_length_nm,
                sleeve.as_deref(),
                *isolated,
                ctx,
            ),
        }
    }
}

/// Resolve every connection in `spec` through the unified [`InterconnectModel`] trait.
pub fn resolve_all_interconnects(
    spec: &AssemblySpec,
    assembly: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
) -> Result<Vec<ResolvedInterconnect>, String> {
    let ctx = InterconnectContext {
        spec,
        assembly,
        projects,
    };
    let mut out = Vec::with_capacity(spec.connections.len());
    for conn in &spec.connections {
        out.push(conn.resolve(&ctx)?);
    }
    Ok(out)
}

/// Collect every pure 3D [`AssemblyMeshPart`] across all resolved connections
/// and all flex / rigid-flex board stiffeners in the assembly.
pub fn collect_assembly_mesh_parts(
    spec: &AssemblySpec,
    assembly: &ResolvedAssembly,
    resolved_interconnects: &[ResolvedInterconnect],
) -> Vec<AssemblyMeshPart> {
    let mut parts = Vec::new();
    for ric in resolved_interconnects {
        parts.extend(ric.mesh_parts.iter().cloned());
    }
    for board in &spec.boards {
        if let Some(rb) = assembly.boards.get(&board.id) {
            parts.extend(build_flex_stiffener_meshes(board, rb));
        }
    }
    parts
}

// ---------------------------------------------------------------------------
// DirectMate resolution
// ---------------------------------------------------------------------------

fn resolve_direct_mate(
    id: &str,
    port_a: &PortRef,
    port_b: &PortRef,
    pin_map: &PinMapMode,
    isolated: bool,
    ctx: &InterconnectContext<'_>,
) -> Result<ResolvedInterconnect, String> {
    let mut findings = Vec::new();
    let mut electrical_edges = Vec::new();
    let mut proxy_pairs: Vec<(u32, u32, Point3, Point3)> = Vec::new();

    let boards = port_pair_boards(port_a, port_b);
    let rp_a = match ctx.assembly.resolve_port(port_a, ctx.projects) {
        Ok(p) => Some(p),
        Err(msg) => {
            findings.push(missing_port_finding(id, port_a, &msg));
            None
        }
    };
    let rp_b = match ctx.assembly.resolve_port(port_b, ctx.projects) {
        Ok(p) => Some(p),
        Err(msg) => {
            findings.push(missing_port_finding(id, port_b, &msg));
            None
        }
    };

    if let (Some(pa), Some(pb)) = (&rp_a, &rp_b) {
        let clocking_mdeg = infer_clocking_mdeg(pa, pb);
        let compat = check_placed_port_compatibility(
            &pa.local,
            &pb.local,
            CompatibilityMode::DirectMate { clocking_mdeg },
        );
        for issue in compat.issues {
            findings.push(AssemblyFinding {
                code: issue.code,
                severity: issue.severity,
                message: format!("DirectMate '{id}': {}", issue.message),
                hint: Some(
                    "Verify connector gender, pitch, pin count, family, and clocking angle.".into(),
                ),
                boards: boards.clone(),
                interconnect: Some(id.to_owned()),
                at_mm: Some(pa.origin_mm),
            });
        }

        let board_a = port_a.board_id().unwrap_or_default().to_owned();
        let conn_a = port_a
            .designator()
            .map(str::to_owned)
            .unwrap_or_else(|| port_a.display_label());
        let board_b = port_b.board_id().unwrap_or_default().to_owned();
        let conn_b = port_b
            .designator()
            .map(str::to_owned)
            .unwrap_or_else(|| port_b.display_label());

        let tf_a = port_a
            .board_id()
            .and_then(|b| ctx.assembly.boards.get(b))
            .map_or(Transform3::IDENTITY, |rb| rb.transform);
        let tf_b = port_b
            .board_id()
            .and_then(|b| ctx.assembly.boards.get(b))
            .map_or(Transform3::IDENTITY, |rb| rb.transform);

        match pin_map {
            PinMapMode::AutoFromGeometry => {
                let matched = match_contacts_by_geometry(
                    &pa.local.contacts,
                    &pb.local.contacts,
                    &tf_a,
                    &tf_b,
                    DEFAULT_CONTACT_MATCH_TOLERANCE_MM,
                );
                if matched.is_empty()
                    && !pa.local.contacts.is_empty()
                    && !pb.local.contacts.is_empty()
                {
                    findings.push(AssemblyFinding {
                        code: "assembly.direct_mate_unaligned_contacts".into(),
                        severity: FindingSeverity::Warning,
                        message: format!(
                            "DirectMate '{id}' found no geometrically coincident contacts within {:.2} mm between {} and {}",
                            DEFAULT_CONTACT_MATCH_TOLERANCE_MM,
                            port_a.display_label(),
                            port_b.display_label()
                        ),
                        hint: Some(
                            "Ensure a matching AssemblyMate aligns both ports, or set an explicit pin_map."
                                .into(),
                        ),
                        boards: boards.clone(),
                        interconnect: Some(id.to_owned()),
                        at_mm: Some(pa.origin_mm),
                    });
                }
                for (ca, cb) in matched {
                    let pos_a = tf_a.apply(ca.position_mm);
                    let pos_b = tf_b.apply(cb.position_mm);
                    proxy_pairs.push((ca.index, cb.index, pos_a, pos_b));
                    electrical_edges.push(ElectricalPinEdge {
                        from_board: board_a.clone(),
                        from_connector: conn_a.clone(),
                        from_pin: ca.designation.clone(),
                        to_board: board_b.clone(),
                        to_connector: conn_b.clone(),
                        to_pin: cb.designation.clone(),
                        conductor: AssemblyConductorRef {
                            connection_id: id.to_owned(),
                            pin_a: ca.index,
                            pin_b: cb.index,
                            wire_id: None,
                        },
                        label: format!("pin {}↔{}", ca.designation, cb.designation),
                    });
                }
            }
            PinMapMode::OneToOne | PinMapMode::Reversed | PinMapMode::Explicit(_) => {
                let pins_a =
                    lookup_connector_pins(ctx.projects, &board_a, &conn_a, id, &mut findings);
                let pins_b =
                    lookup_connector_pins(ctx.projects, &board_b, &conn_b, id, &mut findings);
                if let (Some(cpa), Some(cpb)) = (pins_a, pins_b) {
                    let pairs = resolve_explicit_or_ordered_pairs(
                        id,
                        &board_a,
                        &conn_a,
                        &cpa,
                        &board_b,
                        &conn_b,
                        &cpb,
                        pin_map,
                        &mut findings,
                    );
                    for (idx, (pin_a_str, pin_b_str)) in pairs.into_iter().enumerate() {
                        let pin_a_idx = pa
                            .local
                            .contacts
                            .iter()
                            .find(|c| {
                                c.designation.eq_ignore_ascii_case(&pin_a_str)
                                    || c.index.to_string() == pin_a_str
                            })
                            .map(|c| c.index)
                            .or_else(|| pin_a_str.parse::<u32>().ok())
                            .unwrap_or((idx + 1) as u32);
                        let pin_b_idx = pb
                            .local
                            .contacts
                            .iter()
                            .find(|c| {
                                c.designation.eq_ignore_ascii_case(&pin_b_str)
                                    || c.index.to_string() == pin_b_str
                            })
                            .map(|c| c.index)
                            .or_else(|| pin_b_str.parse::<u32>().ok())
                            .unwrap_or((idx + 1) as u32);
                        let pos_a = pa.contact_position(&pin_a_str).unwrap_or(pa.origin_mm);
                        let pos_b = pb.contact_position(&pin_b_str).unwrap_or(pb.origin_mm);
                        proxy_pairs.push((pin_a_idx, pin_b_idx, pos_a, pos_b));
                        electrical_edges.push(ElectricalPinEdge {
                            from_board: board_a.clone(),
                            from_connector: conn_a.clone(),
                            from_pin: pin_a_str.clone(),
                            to_board: board_b.clone(),
                            to_connector: conn_b.clone(),
                            to_pin: pin_b_str.clone(),
                            conductor: AssemblyConductorRef {
                                connection_id: id.to_owned(),
                                pin_a: pin_a_idx,
                                pin_b: pin_b_idx,
                                wire_id: None,
                            },
                            label: format!("pin {pin_a_str}↔{pin_b_str}"),
                        });
                    }
                }
            }
        }
    }

    let mesh_parts = match (&rp_a, &rp_b) {
        (Some(pa), Some(pb)) => build_direct_mate_contact_proxies(id, pa, pb, &proxy_pairs),
        _ => Vec::new(),
    };

    let map_str = match pin_map {
        PinMapMode::AutoFromGeometry => "Auto from 3D geometry",
        PinMapMode::OneToOne => "1:1 straight",
        PinMapMode::Reversed => "Reversed (1 ↔ N)",
        PinMapMode::Explicit(_) => "Explicit map",
    };
    let summary = format!(
        "{} ↔ {} ({map_str})",
        port_a.display_label(),
        port_b.display_label()
    );
    let detail_lines = vec![format!(
        "{} pin pair(s) · {}",
        electrical_edges.len(),
        if isolated {
            "isolated"
        } else {
            "shared return"
        }
    )];

    let mut mated_connector_pairs = Vec::new();
    if let (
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
    ) = (port_a, port_b)
    {
        mated_connector_pairs.push(((ba.clone(), da.clone()), (bb.clone(), db.clone())));
    }

    Ok(ResolvedInterconnect {
        id: id.to_owned(),
        kind_label: "Direct Mate".into(),
        isolated,
        electrical_edges,
        mechanical_findings: findings,
        bom_items: Vec::new(),
        mesh_parts,
        collision_sweeps: Vec::new(),
        summary,
        detail_lines,
        mated_connector_pairs,
        detail: ResolvedInterconnectDetail::DirectMate,
    })
}

// ---------------------------------------------------------------------------
// FlexInterconnect resolution
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn resolve_flex_interconnect(
    id: &str,
    port_a: &PortRef,
    port_b: &PortRef,
    cable_type: FfcCableType,
    thickness_nm: sparksmith_core::units::Nm,
    min_bend_radius_nm: sparksmith_core::units::Nm,
    nominal_length_nm: Option<sparksmith_core::units::Nm>,
    slack_nm: sparksmith_core::units::Nm,
    waypoints_nm: &[[sparksmith_core::units::Nm; 3]],
    part_number: Option<&str>,
    expect_pin1_to_pin1: bool,
    isolated: bool,
    ctx: &InterconnectContext<'_>,
) -> Result<ResolvedInterconnect, String> {
    let mut findings = Vec::new();
    let boards = port_pair_boards(port_a, port_b);

    let pa = ctx.assembly.resolve_port(port_a, ctx.projects)?;
    let pb = ctx.assembly.resolve_port(port_b, ctx.projects)?;

    // 1. Semantic port compatibility check (family, pitch, positions, thickness).
    let compat = check_placed_port_compatibility(
        &pa.local,
        &pb.local,
        CompatibilityMode::FlexInterconnect {
            cable_thickness_nm: Some(thickness_nm),
        },
    );
    for issue in compat.issues {
        findings.push(AssemblyFinding {
            code: issue.code,
            severity: issue.severity,
            message: format!("FlexInterconnect '{id}': {}", issue.message),
            hint: Some(
                "Match FFC/FPC connector pitch, position count, and supported cable thickness."
                    .into(),
            ),
            boards: boards.clone(),
            interconnect: Some(id.to_owned()),
            at_mm: Some(pa.origin_mm),
        });
    }

    let res = ResolvedFfc::resolve(
        FlexInterconnectInput {
            id,
            port_a,
            port_b,
            cable_type,
            thickness_nm,
            min_bend_radius_nm,
            nominal_length_nm,
            slack_nm,
            waypoints_nm,
        },
        ctx.assembly,
        ctx.projects,
    )?;

    // 2. Bend radius violation.
    if let Some(eff_r) = res.effective_bend_radius_mm
        && eff_r < res.min_bend_radius_mm - 1e-4
    {
        findings.push(AssemblyFinding {
            code: "assembly.ffc_bend_radius_violation".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "FFC '{}' effective bend radius {:.2} mm is below minimum {:.2} mm ({:?})",
                id, eff_r, res.min_bend_radius_mm, res.fold_topology
            ),
            hint: Some(format!(
                "Increase board spacing / Z-offset so bend radius >= {:.2} mm or select a thinner, more flexible FPC.",
                res.min_bend_radius_mm
            )),
            boards: boards.clone(),
            interconnect: Some(id.to_owned()),
            at_mm: Some(pa.origin_mm),
        });
    }

    // 3. Nominal length vs geometric minimum required length.
    if let Some(nom) = nominal_length_nm
        && nom.to_mm_f64() < res.min_required_length_mm - 1e-4
    {
        findings.push(AssemblyFinding {
            code: "assembly.ffc_length_insufficient".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "FFC '{}' nominal length {:.2} mm is shorter than minimum required {:.2} mm",
                id,
                nom.to_mm_f64(),
                res.min_required_length_mm
            ),
            hint: Some(format!(
                "Increase the FFC nominal length to at least {:.1} mm.",
                res.min_required_length_mm.ceil()
            )),
            boards: boards.clone(),
            interconnect: Some(id.to_owned()),
            at_mm: Some(pa.origin_mm),
        });
    }

    // 4. Pin reversal check (`pin 1 <-> pin N`).
    if res.pin_order == FfcPinOrder::Flipped && expect_pin1_to_pin1 {
        findings.push(AssemblyFinding {
            code: "assembly.ffc_pin_reversal".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "FFC '{}' ({} → {}) reverses pin order (Pin 1 → Pin {}) — {}",
                id,
                port_a.display_label(),
                port_b.display_label(),
                res.pin_count,
                res.explanation
            ),
            hint: Some(
                "Switch cable type between Type-A (same-side) and Type-D (opposite-side), or use opposite top/bottom contact ZIF connectors."
                    .into(),
            ),
            boards: boards.clone(),
            interconnect: Some(id.to_owned()),
            at_mm: Some(pa.origin_mm),
        });
    }

    // 5. Electrical pin edges (tagged with per-pin AssemblyConductorRef).
    let board_a = port_a.board_id().unwrap_or_default().to_owned();
    let conn_a = port_a
        .designator()
        .map(str::to_owned)
        .unwrap_or_else(|| port_a.display_label());
    let board_b = port_b.board_id().unwrap_or_default().to_owned();
    let conn_b = port_b
        .designator()
        .map(str::to_owned)
        .unwrap_or_else(|| port_b.display_label());

    let mut electrical_edges = Vec::with_capacity(res.pin_pairs.len());
    for &(pin_a, pin_b) in &res.pin_pairs {
        let des_a = pa
            .local
            .contacts
            .iter()
            .find(|c| c.index == pin_a)
            .map(|c| c.designation.clone())
            .unwrap_or_else(|| pin_a.to_string());
        let des_b = pb
            .local
            .contacts
            .iter()
            .find(|c| c.index == pin_b)
            .map(|c| c.designation.clone())
            .unwrap_or_else(|| pin_b.to_string());
        electrical_edges.push(ElectricalPinEdge {
            from_board: board_a.clone(),
            from_connector: conn_a.clone(),
            from_pin: des_a,
            to_board: board_b.clone(),
            to_connector: conn_b.clone(),
            to_pin: des_b,
            conductor: AssemblyConductorRef {
                connection_id: id.to_owned(),
                pin_a,
                pin_b,
                wire_id: None,
            },
            label: format!("pin {pin_a}→{pin_b}"),
        });
    }

    // 6. BOM row.
    let type_label = match res.cable_type {
        FfcCableType::SameSideTypeA => "Type-A (same-side)",
        FfcCableType::OppositeSideTypeD => "Type-D (opposite-side)",
    };
    let bom_items = vec![UnifiedBomRow {
        kind: BomItemKind::FfcRibbon,
        quantity: 1,
        designators: vec![res.id.clone()],
        value: format!(
            "{}p {:.2}mm pitch {:.1}mm FFC",
            res.pin_count, res.pitch_mm, res.effective_length_mm
        ),
        package: type_label.into(),
        manufacturer: String::new(),
        mpn: part_number.unwrap_or_default().to_owned(),
        notes: format!(
            "{} <-> {} (min_len={:.1}mm)",
            port_a.display_label(),
            port_b.display_label(),
            res.min_required_length_mm
        ),
    }];

    // 7. Parametric 3D per-conductor ribbon meshes.
    let mesh_parts = build_ffc_ribbon_meshes(id, thickness_nm, &res, &pa, &pb);

    // 8. Free-span swept segments (strictly outside legal ZIF engagement zones!)
    //    for mandatory 3D interconnect collision ERC.
    let mut mated_connectors = Vec::new();
    if let PortRef::Component {
        board, designator, ..
    } = port_a
    {
        mated_connectors.push((board.clone(), designator.clone()));
    }
    if let PortRef::Component {
        board, designator, ..
    } = port_b
    {
        mated_connectors.push((board.clone(), designator.clone()));
    }
    let sweep_r = thickness_nm.to_mm_f64().max(0.1) * 0.5;
    let mut collision_sweeps = Vec::new();
    let free_start = res
        .seat_end_idx_a
        .min(res.centerline_mm.len().saturating_sub(1));
    let free_end = res
        .seat_start_idx_b
        .min(res.centerline_mm.len().saturating_sub(1));
    if free_end > free_start {
        for seg in res.centerline_mm[free_start..=free_end].windows(2) {
            if len3(sub3(seg[1], seg[0])) > 1e-4 {
                collision_sweeps.push(InterconnectSweepSegment {
                    start_mm: seg[0],
                    end_mm: seg[1],
                    radius_mm: sweep_r,
                    mated_connectors: mated_connectors.clone(),
                    label: format!("FFC '{id}'"),
                });
            }
        }
    }

    // 9. Human-readable summary & detail lines.
    let pin_order_badge = match res.pin_order {
        FfcPinOrder::Straight => "Straight (Pin 1 → Pin 1)",
        FfcPinOrder::Flipped => "FLIPPED! (Pin 1 → Pin N)",
    };
    let side_str = |s: ContactSide| match s {
        ContactSide::Top => "Top",
        ContactSide::Bottom => "Bottom",
        ContactSide::Dual => "Dual",
    };
    let fold_str = match res.fold_topology {
        FfcFoldTopology::StraightOrSBend => "Straight / S-bend",
        FfcFoldTopology::UFold180 => "180° U/C-fold",
        FfcFoldTopology::LBend90 => "90° L-bend",
    };
    let bend_str = match res.effective_bend_radius_mm {
        Some(r) => format!("R={r:.2} mm (min {:.2} mm)", res.min_bend_radius_mm),
        None => "Flat (no bend)".into(),
    };
    let summary = format!(
        "{}-pin {:.2} mm · {pin_order_badge} · {type_label}",
        res.pin_count, res.pitch_mm
    );
    let mut detail_lines = vec![format!(
        "Contacts: {} → {} · Fold: {fold_str} · Cut length: {:.1} mm (span {:.1} mm) · {bend_str}",
        side_str(res.contact_side_a),
        side_str(res.contact_side_b),
        res.effective_length_mm,
        res.span_mm,
    )];
    if !res.explanation.is_empty() {
        detail_lines.push(res.explanation.clone());
    }

    Ok(ResolvedInterconnect {
        id: id.to_owned(),
        kind_label: "Flex Interconnect".into(),
        isolated,
        electrical_edges,
        mechanical_findings: findings,
        bom_items,
        mesh_parts,
        collision_sweeps,
        summary,
        detail_lines,
        mated_connector_pairs: Vec::new(),
        detail: ResolvedInterconnectDetail::FlexInterconnect(Box::new(res)),
    })
}

// ---------------------------------------------------------------------------
// CableHarness resolution
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn resolve_cable_harness(
    id: &str,
    name: &str,
    wires: &[crate::model::HarnessWire],
    waypoints_nm: &[[sparksmith_core::units::Nm; 3]],
    extra_termination_length_nm: sparksmith_core::units::Nm,
    sleeve: Option<&str>,
    isolated: bool,
    ctx: &InterconnectContext<'_>,
) -> Result<ResolvedInterconnect, String> {
    let res = ResolvedHarness::resolve(
        CableHarnessInput {
            id,
            name,
            wires,
            waypoints_nm,
            extra_termination_length_nm,
            sleeve,
        },
        ctx.assembly,
        ctx.projects,
    )?;

    let mut findings = Vec::new();
    let mut electrical_edges = Vec::new();
    let mut collision_sweeps = Vec::new();

    for (idx, w) in res.wires.iter().enumerate() {
        let from_rp = ctx.assembly.resolve_port(&w.from_port, ctx.projects).ok();
        let to_rp = ctx.assembly.resolve_port(&w.to_port, ctx.projects).ok();
        if let (Some(pa), Some(pb)) = (&from_rp, &to_rp) {
            let compat = check_placed_port_compatibility(
                &pa.local,
                &pb.local,
                CompatibilityMode::CableHarness,
            );
            for issue in compat.issues {
                findings.push(AssemblyFinding {
                    code: issue.code,
                    severity: issue.severity,
                    message: format!("Harness '{id}' wire '{}': {}", w.wire_id, issue.message),
                    hint: None,
                    boards: port_pair_boards(&w.from_port, &w.to_port),
                    interconnect: Some(id.to_owned()),
                    at_mm: Some(pa.origin_mm),
                });
            }
        }

        let pins_a = lookup_connector_pins(
            ctx.projects,
            &w.from_board,
            &w.from_connector,
            id,
            &mut findings,
        );
        let pins_b = lookup_connector_pins(
            ctx.projects,
            &w.to_board,
            &w.to_connector,
            id,
            &mut findings,
        );
        if let (Some(pa), Some(pb)) = (pins_a, pins_b) {
            if !pa.has_pin(&w.from_pin) {
                findings.push(AssemblyFinding {
                    code: "assembly.pin_count_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Harness '{}' wire '{}' references missing pin '{}' on {}:{}",
                        id, w.wire_id, w.from_pin, w.from_board, w.from_connector
                    ),
                    hint: None,
                    boards: vec![w.from_board.clone()],
                    interconnect: Some(id.to_owned()),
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
                        id, w.wire_id, w.to_pin, w.to_board, w.to_connector
                    ),
                    hint: None,
                    boards: vec![w.to_board.clone()],
                    interconnect: Some(id.to_owned()),
                    at_mm: None,
                });
                continue;
            }
            let pin_a = w.from_pin.trim().parse::<u32>().unwrap_or((idx + 1) as u32);
            let pin_b = w.to_pin.trim().parse::<u32>().unwrap_or((idx + 1) as u32);
            electrical_edges.push(ElectricalPinEdge {
                from_board: w.from_board.clone(),
                from_connector: w.from_connector.clone(),
                from_pin: w.from_pin.clone(),
                to_board: w.to_board.clone(),
                to_connector: w.to_connector.clone(),
                to_pin: w.to_pin.clone(),
                conductor: AssemblyConductorRef {
                    connection_id: id.to_owned(),
                    pin_a,
                    pin_b,
                    wire_id: Some(w.wire_id.clone()),
                },
                label: format!("wire '{}'", w.wire_id),
            });
        }

        // Sweep segments outside the first & last connector exit stubs.
        if w.path_mm.len() >= 4 {
            let r = wire_outer_radius_mm(w.awg, w.conductor_kind);
            let mut mated = Vec::new();
            if let PortRef::Component {
                board, designator, ..
            } = &w.from_port
            {
                mated.push((board.clone(), designator.clone()));
            }
            if let PortRef::Component {
                board, designator, ..
            } = &w.to_port
            {
                mated.push((board.clone(), designator.clone()));
            }
            for seg in w.path_mm[1..(w.path_mm.len() - 1)].windows(2) {
                if len3(sub3(seg[1], seg[0])) > 1e-4 {
                    collision_sweeps.push(InterconnectSweepSegment {
                        start_mm: seg[0],
                        end_mm: seg[1],
                        radius_mm: r,
                        mated_connectors: mated.clone(),
                        label: format!("Harness '{id}' wire '{}'", w.wire_id),
                    });
                }
            }
        }
    }

    let sleeve_note = match sleeve {
        Some(s) if !s.trim().is_empty() => format!(" · sleeve: {s}"),
        _ => String::new(),
    };
    let bom_items = vec![UnifiedBomRow {
        kind: BomItemKind::WireHarness,
        quantity: 1,
        designators: vec![res.id.clone()],
        value: format!(
            "{} ({} wires, total {:.1} mm{sleeve_note})",
            res.name,
            res.wires.len(),
            res.total_wire_length_mm
        ),
        package: "Cable Harness".into(),
        manufacturer: String::new(),
        mpn: String::new(),
        notes: "See harness cut-list for wire-by-wire AWG, color & exact cut lengths".into(),
    }];

    let mesh_parts = build_wire_harness_meshes(id, waypoints_nm, sleeve, &res);

    let summary = format!(
        "{} · {} wire(s) · total {:.1} mm{sleeve_note}",
        res.name,
        res.wires.len(),
        res.total_wire_length_mm
    );
    let detail_lines: Vec<String> = res
        .wires
        .iter()
        .map(|w| {
            let kind_tag = match w.conductor_kind {
                ConductorKind::DiscreteWire => "",
                ConductorKind::TwistedPair => " [twisted pair]",
                ConductorKind::CoaxialShielded => " [coax]",
            };
            let color = if w.color.is_empty() {
                "—"
            } else {
                w.color.as_str()
            };
            format!(
                "{} · {}.{}:{} ↔ {}.{}:{} · {} AWG {color}{kind_tag} · cut {:.1} mm",
                w.wire_id,
                w.from_board,
                w.from_connector,
                w.from_pin,
                w.to_board,
                w.to_connector,
                w.to_pin,
                w.awg,
                w.cut_length_mm,
            )
        })
        .collect();

    Ok(ResolvedInterconnect {
        id: id.to_owned(),
        kind_label: "Cable Harness".into(),
        isolated,
        electrical_edges,
        mechanical_findings: findings,
        bom_items,
        mesh_parts,
        collision_sweeps,
        summary,
        detail_lines,
        mated_connector_pairs: Vec::new(),
        detail: ResolvedInterconnectDetail::CableHarness(Box::new(res)),
    })
}

// ---------------------------------------------------------------------------
// Shared helpers & connector pin lookup
// ---------------------------------------------------------------------------

fn infer_clocking_mdeg(pa: &ResolvedPort, pb: &ResolvedPort) -> Angle {
    let cos_a = dot3(pa.index_axis, pb.index_axis).clamp(-1.0, 1.0);
    let sin_a = dot3(cross3(pa.index_axis, pb.index_axis), pa.mating_axis);
    let deg = sin_a.atan2(cos_a).to_degrees().rem_euclid(360.0);
    Angle::from_degrees_f64_rounded(deg).unwrap_or(Angle::ZERO)
}

fn port_pair_boards(a: &PortRef, b: &PortRef) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ba) = a.board_id() {
        out.push(ba.to_owned());
    }
    if let Some(bb) = b.board_id()
        && !out.iter().any(|x| x == bb)
    {
        out.push(bb.to_owned());
    }
    out
}

fn missing_port_finding(ic_id: &str, port: &PortRef, msg: &str) -> AssemblyFinding {
    AssemblyFinding {
        code: "assembly.missing_port".into(),
        severity: FindingSeverity::Error,
        message: format!(
            "Connection '{ic_id}' references unresolved port '{}': {msg}",
            port.display_label()
        ),
        hint: Some("Check board id, component designator, and declared MatingPort name.".into()),
        boards: port
            .board_id()
            .map(|b| vec![b.to_owned()])
            .unwrap_or_default(),
        interconnect: Some(ic_id.to_owned()),
        at_mm: None,
    }
}

pub(crate) struct ConnectorPins {
    ordered: Vec<(String, Option<String>)>,
    by_key: BTreeMap<String, Option<String>>,
}

impl ConnectorPins {
    pub(crate) fn count(&self) -> usize {
        self.ordered.len()
    }

    pub(crate) fn has_pin(&self, key: &str) -> bool {
        self.by_key.contains_key(&key.to_ascii_uppercase())
    }

    pub(crate) fn net_of(&self, key: &str) -> Option<String> {
        self.by_key
            .get(&key.to_ascii_uppercase())
            .and_then(|o| o.clone())
    }
}

pub(crate) fn connector_pins_silent(
    projects: &BTreeMap<String, &Project>,
    board_id: &str,
    designator: &str,
) -> Option<ConnectorPins> {
    let project = projects.get(board_id).copied()?;
    let inst = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(designator))?;
    let comp = project.library.component(inst.component)?;
    let mut ordered = Vec::new();
    let mut by_key: BTreeMap<String, Option<String>> = BTreeMap::new();

    let mut net_by_terminal: BTreeMap<sparksmith_core::ids::TerminalId, Option<String>> =
        BTreeMap::new();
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
        by_key.insert(term.name.to_ascii_uppercase(), net_name.clone());
        net_by_terminal.insert(term.id, net_name);
    }
    if let Ok(resolved) = sparksmith_core::instances::resolve(&project.library, inst)
        && let Some(phys) = resolved.physical
    {
        for pad in &phys.footprint.definition.pads {
            if pad.number.is_empty() {
                continue;
            }
            if let Some(pkg_term) = pad.terminal
                && let Some(comp_term) = phys.binding.definition.terminal_of(pkg_term)
                && let Some(net_name) = net_by_terminal.get(&comp_term)
            {
                by_key
                    .entry(pad.number.to_ascii_uppercase())
                    .or_insert_with(|| net_name.clone());
            }
        }
    }
    Some(ConnectorPins { ordered, by_key })
}

fn lookup_connector_pins(
    projects: &BTreeMap<String, &Project>,
    board_id: &str,
    designator: &str,
    ic_id: &str,
    findings: &mut Vec<AssemblyFinding>,
) -> Option<ConnectorPins> {
    let project = projects.get(board_id).copied()?;
    let Some(_) = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(designator))
    else {
        findings.push(AssemblyFinding {
            code: "assembly.missing_connector".into(),
            severity: FindingSeverity::Error,
            message: format!(
                "Connection '{ic_id}' references connector '{designator}' not found on board '{board_id}'"
            ),
            hint: None,
            boards: vec![board_id.to_owned()],
            interconnect: Some(ic_id.to_owned()),
            at_mm: None,
        });
        return None;
    };
    connector_pins_silent(projects, board_id, designator)
}

#[allow(clippy::too_many_arguments)]
fn resolve_explicit_or_ordered_pairs(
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
        PinMapMode::OneToOne | PinMapMode::AutoFromGeometry => {
            if pins_a.count() != pins_b.count() {
                findings.push(AssemblyFinding {
                    code: "assembly.pin_count_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "DirectMate '{}' mates {}:{} ({} pins) with {}:{} ({} pins)",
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
                        "DirectMate '{}' mates {}:{} ({} pins) with {}:{} ({} pins)",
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
                            "DirectMate '{ic_id}' explicit pin '{pa}' not found on {board_a}:{conn_a}"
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
                            "DirectMate '{ic_id}' explicit pin '{pb}' not found on {board_b}:{conn_b}"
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
