//! Unified [`InterconnectModel`] abstraction and [`ResolvedInterconnect`] payload.
//!
//! Every interconnect kind (`BoardToBoardLink`, `FfcRibbonLink`, `WireHarnessLink`)
//! implements [`InterconnectModel::resolve`], emitting electrical pin edges,
//! mechanical/layout findings, BOM rows, and pure 3D [`AssemblyMeshPart`] geometry
//! so `erc.rs`, `bom.rs`, `assembly_ui.rs`, and downstream 3D scene builders
//! consume interconnects uniformly without duplicating per-variant match switches.
use crate::bom::{BomItemKind, UnifiedBomRow};
use crate::erc::{AssemblyFinding, FindingSeverity};
use crate::ffc::{FfcFoldTopology, FfcPinOrder, ResolvedFfc};
use crate::flex::build_flex_stiffener_meshes;
use crate::harness::ResolvedHarness;
use crate::mates::ResolvedAssembly;
use crate::mesh::{
    AssemblyMeshPart, build_b2b_meshes, build_ffc_ribbon_meshes, build_wire_harness_meshes,
};
use crate::model::{
    AssemblySpec, BoardToBoardLink, ConductorKind, ContactSide, FfcCableType, FfcRibbonLink,
    Interconnect, PinMapMode, WireHarnessLink,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::ids::Endpoint;
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// Shared read-only context passed into [`InterconnectModel::resolve`].
pub struct InterconnectContext<'a> {
    pub spec: &'a AssemblySpec,
    pub assembly: &'a ResolvedAssembly,
    pub projects: &'a BTreeMap<String, &'a Project>,
}

/// One resolved pin-to-pin electrical connection edge spanning two board connectors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElectricalPinEdge {
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub label: String,
}

/// Single typed interconnect-specific resolved payload carried on [`ResolvedInterconnect`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedInterconnectDetail {
    BoardToBoard,
    FfcRibbon(Box<ResolvedFfc>),
    WireHarness(Box<ResolvedHarness>),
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
            ResolvedInterconnectDetail::FfcRibbon(ffc) => Some(ffc),
            _ => None,
        }
    }

    pub fn harness(&self) -> Option<&ResolvedHarness> {
        match &self.detail {
            ResolvedInterconnectDetail::WireHarness(harness) => Some(harness),
            _ => None,
        }
    }
}

/// Uniform resolution trait implemented by every interconnect model.
pub trait InterconnectModel {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String>;
}

impl Interconnect {
    /// Borrow the underlying [`InterconnectModel`] trait object.
    pub fn as_model(&self) -> &dyn InterconnectModel {
        match self {
            Self::BoardToBoard(link) => link,
            Self::FfcRibbon(link) => link,
            Self::WireHarness(link) => link,
        }
    }
}

impl InterconnectModel for Interconnect {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String> {
        self.as_model().resolve(ctx)
    }
}

/// Resolve every interconnect in `spec` through the unified [`InterconnectModel`] trait.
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
    let mut out = Vec::with_capacity(spec.interconnects.len());
    for ic in &spec.interconnects {
        out.push(ic.resolve(&ctx)?);
    }
    Ok(out)
}

/// Collect every pure 3D [`AssemblyMeshPart`] across all resolved interconnects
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
// InterconnectModel implementations
// ---------------------------------------------------------------------------

impl InterconnectModel for BoardToBoardLink {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String> {
        let mut findings = Vec::new();
        let mut electrical_edges = Vec::new();

        let pins_a = lookup_connector_pins(
            ctx.projects,
            &self.board_a,
            &self.connector_a,
            &self.id,
            &mut findings,
        );
        let pins_b = lookup_connector_pins(
            ctx.projects,
            &self.board_b,
            &self.connector_b,
            &self.id,
            &mut findings,
        );

        let mut pin_count = 0usize;
        if let (Some(pa), Some(pb)) = (pins_a, pins_b) {
            let pairs = resolve_b2b_pairs(
                &self.id,
                &self.board_a,
                &self.connector_a,
                &pa,
                &self.board_b,
                &self.connector_b,
                &pb,
                &self.pin_map,
                &mut findings,
            );
            pin_count = pairs.len().max(pa.count().min(pb.count()));
            for (pin_a, pin_b) in pairs {
                let label = format!("pin {pin_a}↔{pin_b}");
                electrical_edges.push(ElectricalPinEdge {
                    from_board: self.board_a.clone(),
                    from_connector: self.connector_a.clone(),
                    from_pin: pin_a,
                    to_board: self.board_b.clone(),
                    to_connector: self.connector_b.clone(),
                    to_pin: pin_b,
                    label,
                });
            }
        }

        let mesh_parts = match (
            ctx.assembly
                .connector_frame(&self.board_a, &self.connector_a, ctx.projects),
            ctx.assembly
                .connector_frame(&self.board_b, &self.connector_b, ctx.projects),
        ) {
            (Ok(anchor_a), Ok(anchor_b)) => build_b2b_meshes(self, pin_count, &anchor_a, &anchor_b),
            _ => Vec::new(),
        };

        let map_str = match &self.pin_map {
            PinMapMode::OneToOne => "1:1 straight",
            PinMapMode::Reversed => "Reversed (1 ↔ N)",
            PinMapMode::Explicit(_) => "Explicit map",
        };
        let summary = format!(
            "{}.{} ↔ {}.{} ({map_str})",
            self.board_a, self.connector_a, self.board_b, self.connector_b
        );
        let detail_lines = vec![format!(
            "{} pin pair(s) · {}",
            electrical_edges.len(),
            if self.isolated {
                "isolated"
            } else {
                "shared return"
            }
        )];

        Ok(ResolvedInterconnect {
            id: self.id.clone(),
            kind_label: "Board-to-Board".into(),
            isolated: self.isolated,
            electrical_edges,
            mechanical_findings: findings,
            bom_items: Vec::new(),
            mesh_parts,
            summary,
            detail_lines,
            mated_connector_pairs: vec![(
                (self.board_a.clone(), self.connector_a.clone()),
                (self.board_b.clone(), self.connector_b.clone()),
            )],
            detail: ResolvedInterconnectDetail::BoardToBoard,
        })
    }
}

impl InterconnectModel for FfcRibbonLink {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String> {
        let res = ResolvedFfc::resolve(self, ctx.assembly, ctx.projects)?;
        let mut findings = Vec::new();

        // 1. Check bend radius violation.
        if let Some(eff_r) = res.effective_bend_radius_mm
            && eff_r < res.min_bend_radius_mm - 1e-4
        {
            findings.push(AssemblyFinding {
                code: "assembly.ffc_bend_radius_violation".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "FFC '{}' effective bend radius {:.2} mm is below minimum {:.2} mm ({:?})",
                    self.id, eff_r, res.min_bend_radius_mm, res.fold_topology
                ),
                hint: Some(format!(
                    "Increase board spacing / Z-offset so bend radius >= {:.2} mm or select a thinner, more flexible FPC.",
                    res.min_bend_radius_mm
                )),
                boards: vec![self.board_a.clone(), self.board_b.clone()],
                interconnect: Some(self.id.clone()),
                at_mm: None,
            });
        }

        // 2. Check nominal length vs geometric minimum required length.
        if let Some(nom) = self.nominal_length_nm
            && nom.to_mm_f64() < res.min_required_length_mm - 1e-4
        {
            findings.push(AssemblyFinding {
                code: "assembly.ffc_length_insufficient".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "FFC '{}' nominal length {:.2} mm is shorter than minimum required {:.2} mm",
                    self.id,
                    nom.to_mm_f64(),
                    res.min_required_length_mm
                ),
                hint: Some(format!(
                    "Increase the FFC nominal length to at least {:.1} mm.",
                    res.min_required_length_mm.ceil()
                )),
                boards: vec![self.board_a.clone(), self.board_b.clone()],
                interconnect: Some(self.id.clone()),
                at_mm: None,
            });
        }

        // 3. Check FFC pin reversal (`pin 1 <-> pin N`).
        if res.pin_order == FfcPinOrder::Flipped && self.expect_pin1_to_pin1 {
            findings.push(AssemblyFinding {
                code: "assembly.ffc_pin_reversal".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "FFC '{}' ({}:{} → {}:{}) reverses pin order (Pin 1 → Pin {}) — {}",
                    self.id,
                    self.board_a,
                    self.connector_a,
                    self.board_b,
                    self.connector_b,
                    self.pin_count,
                    res.explanation
                ),
                hint: Some(
                    "Switch cable type between Type-A (same-side) and Type-D (opposite-side), or change one connector between top and bottom contact."
                        .into(),
                ),
                boards: vec![self.board_a.clone(), self.board_b.clone()],
                interconnect: Some(self.id.clone()),
                at_mm: None,
            });
        }

        // 4. Connector pin count validation & electrical pin edges.
        let pins_a = lookup_connector_pins(
            ctx.projects,
            &self.board_a,
            &self.connector_a,
            &self.id,
            &mut findings,
        );
        let pins_b = lookup_connector_pins(
            ctx.projects,
            &self.board_b,
            &self.connector_b,
            &self.id,
            &mut findings,
        );

        let mut electrical_edges = Vec::new();
        if let (Some(pa), Some(pb)) = (pins_a, pins_b) {
            if pa.count() != self.pin_count as usize || pb.count() != self.pin_count as usize {
                findings.push(AssemblyFinding {
                    code: "assembly.pin_count_mismatch".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "FFC '{}' specifies {} pins, but {}:{} has {} and {}:{} has {}",
                        self.id,
                        self.pin_count,
                        self.board_a,
                        self.connector_a,
                        pa.count(),
                        self.board_b,
                        self.connector_b,
                        pb.count()
                    ),
                    hint: Some("Match FFC pin_count and both ZIF connector footprints.".into()),
                    boards: vec![self.board_a.clone(), self.board_b.clone()],
                    interconnect: Some(self.id.clone()),
                    at_mm: None,
                });
            }

            for &(pin_a, pin_b) in &res.pin_pairs {
                electrical_edges.push(ElectricalPinEdge {
                    from_board: self.board_a.clone(),
                    from_connector: self.connector_a.clone(),
                    from_pin: pin_a.to_string(),
                    to_board: self.board_b.clone(),
                    to_connector: self.connector_b.clone(),
                    to_pin: pin_b.to_string(),
                    label: format!("pin {pin_a}→{pin_b}"),
                });
            }
        }

        // 5. BOM row.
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
            mpn: self.part_number.clone().unwrap_or_default(),
            notes: format!(
                "{}:{} <-> {}:{} (min_len={:.1}mm)",
                self.board_a,
                self.connector_a,
                self.board_b,
                self.connector_b,
                res.min_required_length_mm
            ),
        }];

        // 6. Parametric 3D ribbon mesh parts.
        let anchor_a =
            ctx.assembly
                .connector_frame(&self.board_a, &self.connector_a, ctx.projects)?;
        let anchor_b =
            ctx.assembly
                .connector_frame(&self.board_b, &self.connector_b, ctx.projects)?;
        let mesh_parts = build_ffc_ribbon_meshes(self, &res, &anchor_a, &anchor_b);

        // 7. Human-readable summary & detail lines for uniform UI display.
        let pin_order_badge = match res.pin_order {
            FfcPinOrder::Straight => "Straight (Pin 1 → Pin 1)",
            FfcPinOrder::Flipped => "FLIPPED! (Pin 1 → Pin N)",
        };
        let side_str = |s: ContactSide| match s {
            ContactSide::TopContact => "Top",
            ContactSide::BottomContact => "Bottom",
        };
        let fold_str = match res.fold_topology {
            FfcFoldTopology::StraightOrSBend => "Straight / S-bend",
            FfcFoldTopology::UFold180 => "180° U-fold",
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
            id: self.id.clone(),
            kind_label: "FFC Jumper".into(),
            isolated: self.isolated,
            electrical_edges,
            mechanical_findings: findings,
            bom_items,
            mesh_parts,
            summary,
            detail_lines,
            mated_connector_pairs: Vec::new(),
            detail: ResolvedInterconnectDetail::FfcRibbon(Box::new(res)),
        })
    }
}

impl InterconnectModel for WireHarnessLink {
    fn resolve(&self, ctx: &InterconnectContext<'_>) -> Result<ResolvedInterconnect, String> {
        let res = ResolvedHarness::resolve(self, ctx.assembly, ctx.projects)?;
        let mut findings = Vec::new();
        let mut electrical_edges = Vec::new();

        for w in &self.wires {
            let pins_a = lookup_connector_pins(
                ctx.projects,
                &w.from_board,
                &w.from_connector,
                &self.id,
                &mut findings,
            );
            let pins_b = lookup_connector_pins(
                ctx.projects,
                &w.to_board,
                &w.to_connector,
                &self.id,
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
                        self.id, w.wire_id, w.from_pin, w.from_board, w.from_connector
                    ),
                    hint: None,
                    boards: vec![w.from_board.clone()],
                    interconnect: Some(self.id.clone()),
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
                        self.id, w.wire_id, w.to_pin, w.to_board, w.to_connector
                    ),
                    hint: None,
                    boards: vec![w.to_board.clone()],
                    interconnect: Some(self.id.clone()),
                    at_mm: None,
                });
                continue;
            }
            electrical_edges.push(ElectricalPinEdge {
                from_board: w.from_board.clone(),
                from_connector: w.from_connector.clone(),
                from_pin: w.from_pin.clone(),
                to_board: w.to_board.clone(),
                to_connector: w.to_connector.clone(),
                to_pin: w.to_pin.clone(),
                label: format!("wire '{}'", w.wire_id),
            });
        }

        let sleeve_note = match &self.sleeve {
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
            package: "Wire Harness".into(),
            manufacturer: String::new(),
            mpn: String::new(),
            notes: "See harness cut-list for wire-by-wire AWG, color & exact cut lengths".into(),
        }];

        let mesh_parts = build_wire_harness_meshes(self, &res, ctx.assembly, ctx.projects);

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
            id: self.id.clone(),
            kind_label: "Cable Harness".into(),
            isolated: self.isolated,
            electrical_edges,
            mechanical_findings: findings,
            bom_items,
            mesh_parts,
            summary,
            detail_lines,
            mated_connector_pairs: Vec::new(),
            detail: ResolvedInterconnectDetail::WireHarness(Box::new(res)),
        })
    }
}

// ---------------------------------------------------------------------------
// Shared connector pin lookup
// ---------------------------------------------------------------------------

pub(crate) struct ConnectorPins {
    /// Ordered pin keys (1-based index strings) -> optional net name.
    ordered: Vec<(String, Option<String>)>,
    /// Case-insensitive lookup by pin number/name OR 1-based position string.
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
                "Interconnect '{ic_id}' references connector '{designator}' not found on board '{board_id}'"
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
