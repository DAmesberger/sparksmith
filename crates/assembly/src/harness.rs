//! Multi-conductor wire harness 3D routed path and exact cut-length solver.
use crate::mates::ResolvedAssembly;
use crate::model::{ConductorKind, WireHarnessLink};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// Resolved routing and exact cut length for one wire in a harness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedWire {
    pub harness_id: String,
    pub harness_name: String,
    pub wire_id: String,
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub awg: u8,
    pub color: String,
    #[serde(default)]
    pub conductor_kind: ConductorKind,
    pub signal_hint: Option<String>,
    /// Full 3D polyline in assembly mm: `[from_anchor, ...waypoints, to_anchor]`.
    pub path_mm: Vec<Point3>,
    /// Geometric polyline path length between connector anchors (mm).
    pub routed_length_mm: f64,
    /// Termination / strip / service allowance (mm).
    pub termination_allowance_mm: f64,
    /// Final exact cut length (`routed_length_mm + termination_allowance_mm`), mm.
    pub cut_length_mm: f64,
}

/// Complete resolved wire harness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedHarness {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeve: Option<String>,
    pub wires: Vec<ResolvedWire>,
    pub total_wire_length_mm: f64,
}

impl ResolvedHarness {
    /// Resolve every wire's 3D polyline and exact cut length from the solved
    /// assembly connector anchors and harness waypoints.
    pub fn resolve(
        link: &WireHarnessLink,
        assembly: &ResolvedAssembly,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<Self, String> {
        let extra_mm = link.extra_termination_length_nm.to_mm_f64();
        let default_wps: Vec<Point3> = link
            .route_waypoints_nm
            .iter()
            .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
            .collect();

        let mut wires = Vec::with_capacity(link.wires.len());
        let mut total_wire_length_mm = 0.0;

        for w in &link.wires {
            let from_anchor =
                assembly.connector_frame(&w.from_board, &w.from_connector, projects)?;
            let to_anchor = assembly.connector_frame(&w.to_board, &w.to_connector, projects)?;
            let wps: Vec<Point3> = match &w.waypoints_override_nm {
                Some(ov) => ov
                    .iter()
                    .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
                    .collect(),
                None => default_wps.clone(),
            };

            let mut path_mm = Vec::with_capacity(wps.len() + 2);
            path_mm.push(from_anchor.frame_in_board.translation);
            path_mm.extend(wps);
            path_mm.push(to_anchor.frame_in_board.translation);

            let routed_length_mm = polyline_length(&path_mm);
            let cut_length_mm = routed_length_mm + extra_mm;
            total_wire_length_mm += cut_length_mm;

            wires.push(ResolvedWire {
                harness_id: link.id.clone(),
                harness_name: link.name.clone(),
                wire_id: w.wire_id.clone(),
                from_board: w.from_board.clone(),
                from_connector: w.from_connector.clone(),
                from_pin: w.from_pin.clone(),
                to_board: w.to_board.clone(),
                to_connector: w.to_connector.clone(),
                to_pin: w.to_pin.clone(),
                awg: w.awg,
                color: w.color.clone(),
                conductor_kind: w.conductor_kind,
                signal_hint: w.signal_hint.clone(),
                path_mm,
                routed_length_mm,
                termination_allowance_mm: extra_mm,
                cut_length_mm,
            });
        }

        Ok(Self {
            id: link.id.clone(),
            name: link.name.clone(),
            sleeve: link.sleeve.clone(),
            wires,
            total_wire_length_mm,
        })
    }
}

fn polyline_length(pts: &[Point3]) -> f64 {
    pts.windows(2)
        .map(|seg| {
            let dx = seg[1][0] - seg[0][0];
            let dy = seg[1][1] - seg[0][1];
            let dz = seg[1][2] - seg[0][2];
            (dx * dx + dy * dy + dz * dz).sqrt()
        })
        .sum()
}
