//! Unified multi-board BOM, FFC/FPC ribbon schedule, and wire harness cut-list.
use crate::ffc::ResolvedFfc;
use crate::harness::{ResolvedHarness, ResolvedWire};
use crate::mates::ResolvedAssembly;
use crate::model::{AssemblySpec, FfcCableType, Interconnect};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::completeness;
use sparksmith_core::fabrication::assembly as fab_asm;
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// Category of an item in the unified multi-board BOM.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BomItemKind {
    BoardComponent,
    FfcRibbon,
    WireHarness,
}

/// One rolled-up line in the unified multi-board bill of materials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnifiedBomLine {
    pub kind: BomItemKind,
    pub quantity: usize,
    pub designators: Vec<String>,
    pub value: String,
    pub package: String,
    pub manufacturer: String,
    pub mpn: String,
    pub notes: String,
}

/// Complete multi-board BOM + FFC ribbon list + wire harness cut-list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnifiedAssemblyBom {
    pub assembly_name: String,
    pub lines: Vec<UnifiedBomLine>,
    pub ffc_ribbons: Vec<ResolvedFfc>,
    pub harness_wires: Vec<ResolvedWire>,
}

/// Build the unified multi-board BOM, FFC ribbon schedule, and wire harness
/// cut-list from `spec` and loaded child `projects`.
pub fn build_unified_bom(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
) -> Result<UnifiedAssemblyBom, String> {
    let resolved = ResolvedAssembly::solve(spec, projects)?;

    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Key {
        mpn: String,
        manufacturer: String,
        value: String,
        package: String,
    }
    let mut grouped: BTreeMap<Key, Vec<String>> = BTreeMap::new();

    // 1. Roll up every child board's fitted components with board-prefixed designators.
    for entry in &spec.boards {
        let project = projects
            .get(&entry.id)
            .copied()
            .ok_or_else(|| format!("assembly.bom: missing project for board '{}'", entry.id))?;
        let prefix = entry.effective_prefix();
        let report = completeness::bom(project).map_err(|e| e.to_string())?;
        for line in report.lines.iter().filter(|l| l.fitted) {
            let value = match line.instances.first().and_then(|id| project.instance(*id)) {
                Some(first) => {
                    fab_asm::instance_value(project, first, &completeness::assembly(project, first))
                        .map_err(|e| e.to_string())?
                }
                None => String::new(),
            };
            let package = line
                .instances
                .first()
                .and_then(|id| project.instance(*id))
                .and_then(|i| fab_asm::package_name(project, i))
                .unwrap_or_default();
            let key = Key {
                mpn: line.mpn.clone().unwrap_or_default(),
                manufacturer: line.manufacturer.clone().unwrap_or_default(),
                value,
                package,
            };
            let des = grouped.entry(key).or_default();
            for d in &line.designators {
                des.push(format!("{prefix}:{d}"));
            }
        }
    }

    let mut lines: Vec<UnifiedBomLine> = grouped
        .into_iter()
        .map(|(k, designators)| UnifiedBomLine {
            kind: BomItemKind::BoardComponent,
            quantity: designators.len(),
            designators,
            value: k.value,
            package: k.package,
            manufacturer: k.manufacturer,
            mpn: k.mpn,
            notes: String::new(),
        })
        .collect();

    // 2. Roll up FFC/FPC ribbons & wire harnesses.
    let mut ffc_ribbons = Vec::new();
    let mut harness_wires = Vec::new();

    for ic in &spec.interconnects {
        match ic {
            Interconnect::FfcRibbon(link) => {
                let ffc = ResolvedFfc::resolve(link, &resolved, projects)?;
                let type_label = match ffc.cable_type {
                    FfcCableType::SameSideTypeA => "Type-A (same-side)",
                    FfcCableType::OppositeSideTypeD => "Type-D (opposite-side)",
                };
                lines.push(UnifiedBomLine {
                    kind: BomItemKind::FfcRibbon,
                    quantity: 1,
                    designators: vec![ffc.id.clone()],
                    value: format!(
                        "{}p {:.2}mm pitch {:.1}mm FFC",
                        ffc.pin_count, ffc.pitch_mm, ffc.effective_length_mm
                    ),
                    package: type_label.into(),
                    manufacturer: String::new(),
                    mpn: link.part_number.clone().unwrap_or_default(),
                    notes: format!(
                        "{}:{} <-> {}:{} (min_len={:.1}mm)",
                        link.board_a,
                        link.connector_a,
                        link.board_b,
                        link.connector_b,
                        ffc.min_required_length_mm
                    ),
                });
                ffc_ribbons.push(ffc);
            }
            Interconnect::WireHarness(link) => {
                let h = ResolvedHarness::resolve(link, &resolved, projects)?;
                lines.push(UnifiedBomLine {
                    kind: BomItemKind::WireHarness,
                    quantity: 1,
                    designators: vec![h.id.clone()],
                    value: format!(
                        "{} ({} wires, total {:.1} mm)",
                        h.name,
                        h.wires.len(),
                        h.total_wire_length_mm
                    ),
                    package: "Wire Harness".into(),
                    manufacturer: String::new(),
                    mpn: String::new(),
                    notes: "See harness cut-list for wire-by-wire AWG, color & exact cut lengths"
                        .into(),
                });
                harness_wires.extend(h.wires);
            }
            Interconnect::BoardToBoard(_) => {}
        }
    }

    Ok(UnifiedAssemblyBom {
        assembly_name: spec.name.clone(),
        lines,
        ffc_ribbons,
        harness_wires,
    })
}

/// Render the unified multi-board BOM as CSV.
pub fn unified_bom_csv(bom: &UnifiedAssemblyBom) -> String {
    let mut out = String::new();
    csv_row(
        &mut out,
        &[
            "Line",
            "Kind",
            "Quantity",
            "Designators",
            "Value",
            "Package",
            "Manufacturer",
            "MPN",
            "Notes",
        ],
    );
    for (idx, line) in bom.lines.iter().enumerate() {
        let kind = match line.kind {
            BomItemKind::BoardComponent => "component",
            BomItemKind::FfcRibbon => "ffc_ribbon",
            BomItemKind::WireHarness => "wire_harness",
        };
        csv_row(
            &mut out,
            &[
                &(idx + 1).to_string(),
                kind,
                &line.quantity.to_string(),
                &line.designators.join(" "),
                &line.value,
                &line.package,
                &line.manufacturer,
                &line.mpn,
                &line.notes,
            ],
        );
    }
    out
}

/// Render the wire harness cut-list as CSV.
pub fn harness_cut_list_csv(bom: &UnifiedAssemblyBom) -> String {
    let mut out = String::new();
    csv_row(
        &mut out,
        &[
            "Harness",
            "Wire",
            "From",
            "To",
            "AWG",
            "Color",
            "Signal",
            "Routed_mm",
            "Allowance_mm",
            "Cut_Length_mm",
        ],
    );
    for w in &bom.harness_wires {
        let from = format!("{}:{}:{}", w.from_board, w.from_connector, w.from_pin);
        let to = format!("{}:{}:{}", w.to_board, w.to_connector, w.to_pin);
        csv_row(
            &mut out,
            &[
                &w.harness_id,
                &w.wire_id,
                &from,
                &to,
                &w.awg.to_string(),
                &w.color,
                w.signal_hint.as_deref().unwrap_or(""),
                &format!("{:.2}", w.routed_length_mm),
                &format!("{:.2}", w.termination_allowance_mm),
                &format!("{:.2}", w.cut_length_mm),
            ],
        );
    }
    out
}

fn csv_row(out: &mut String, fields: &[&str]) {
    let quoted: Vec<String> = fields.iter().map(|f| fab_asm::csv_field(f)).collect();
    out.push_str(&quoted.join(","));
    out.push('\n');
}
