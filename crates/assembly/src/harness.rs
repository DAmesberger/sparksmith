//! Port-contact-anchored multi-conductor wire/cable harness 3D routed path and
//! exact cut-length solver.
use crate::mates::ResolvedAssembly;
use crate::mesh::{add3, len3, scale3, sub3};
use crate::model::{ConductorKind, HarnessWire, PortRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::model::Project;
use sparksmith_core::units::Nm;
use std::collections::BTreeMap;

/// Straight wire exit stub extending out of each connector cavity along `+mating_axis` (mm).
pub const HARNESS_EXIT_STUB_MM: f64 = 2.0;

/// Inputs for resolving one `AssemblyConnection::CableHarness`.
#[derive(Clone, Copy, Debug)]
pub struct CableHarnessInput<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub wires: &'a [HarnessWire],
    pub waypoints_nm: &'a [[Nm; 3]],
    pub extra_termination_length_nm: Nm,
    pub sleeve: Option<&'a str>,
}

/// Resolved routing and exact cut length for one wire in a cable harness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedWire {
    pub harness_id: String,
    pub harness_name: String,
    pub wire_id: String,
    pub from_port: PortRef,
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_port: PortRef,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub awg: u8,
    pub color: String,
    #[serde(default)]
    pub conductor_kind: ConductorKind,
    pub signal_hint: Option<String>,
    /// Full 3D polyline in assembly mm:
    /// `[from_contact, from_exit_stub, ...waypoints, to_exit_stub, to_contact]`.
    pub path_mm: Vec<Point3>,
    /// Geometric polyline path length between exact per-pin contact points (mm).
    pub routed_length_mm: f64,
    /// Termination / strip / service allowance (mm).
    pub termination_allowance_mm: f64,
    /// Final exact cut length (`routed_length_mm + termination_allowance_mm`), mm.
    pub cut_length_mm: f64,
}

/// Complete resolved cable harness.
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
    /// Resolve every wire's 3D polyline from exact per-pin 3D `PortContact`
    /// coordinates and tangent exit stubs along each port's `mating_axis`.
    pub fn resolve(
        input: CableHarnessInput<'_>,
        assembly: &ResolvedAssembly,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<Self, String> {
        let extra_mm = input.extra_termination_length_nm.to_mm_f64();
        let default_wps: Vec<Point3> = input
            .waypoints_nm
            .iter()
            .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
            .collect();

        let mut wires = Vec::with_capacity(input.wires.len());
        let mut total_wire_length_mm = 0.0;

        for w in input.wires {
            let from_rp = assembly.resolve_port(&w.from_port, projects)?;
            let to_rp = assembly.resolve_port(&w.to_port, projects)?;

            let from_contact = from_rp
                .contact_position(&w.from_pin)
                .unwrap_or(from_rp.origin_mm);
            let to_contact = to_rp.contact_position(&w.to_pin).unwrap_or(to_rp.origin_mm);

            let stub_a = HARNESS_EXIT_STUB_MM + from_rp.local.engagement_mm.max(0.0);
            let stub_b = HARNESS_EXIT_STUB_MM + to_rp.local.engagement_mm.max(0.0);
            let from_exit = add3(from_contact, scale3(from_rp.mating_axis, stub_a));
            let to_exit = add3(to_contact, scale3(to_rp.mating_axis, stub_b));

            let wps: Vec<Point3> = match &w.waypoints_override_nm {
                Some(ov) => ov
                    .iter()
                    .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
                    .collect(),
                None => default_wps.clone(),
            };

            let mut path_mm = Vec::with_capacity(wps.len() + 4);
            path_mm.push(from_contact);
            if len3(sub3(from_exit, from_contact)) > 1e-4 {
                path_mm.push(from_exit);
            }
            for wp in wps {
                if path_mm
                    .last()
                    .is_none_or(|prev| len3(sub3(wp, *prev)) > 1e-4)
                {
                    path_mm.push(wp);
                }
            }
            if path_mm
                .last()
                .is_none_or(|prev| len3(sub3(to_exit, *prev)) > 1e-4)
            {
                path_mm.push(to_exit);
            }
            if path_mm
                .last()
                .is_none_or(|prev| len3(sub3(to_contact, *prev)) > 1e-4)
            {
                path_mm.push(to_contact);
            }

            let routed_length_mm = polyline_length(&path_mm);
            let cut_length_mm = routed_length_mm + extra_mm;
            total_wire_length_mm += cut_length_mm;

            let from_board = w.from_port.board_id().unwrap_or_default().to_owned();
            let from_connector = w
                .from_port
                .designator()
                .map(str::to_owned)
                .unwrap_or_else(|| w.from_port.display_label());
            let to_board = w.to_port.board_id().unwrap_or_default().to_owned();
            let to_connector = w
                .to_port
                .designator()
                .map(str::to_owned)
                .unwrap_or_else(|| w.to_port.display_label());

            wires.push(ResolvedWire {
                harness_id: input.id.to_owned(),
                harness_name: input.name.to_owned(),
                wire_id: w.wire_id.clone(),
                from_port: w.from_port.clone(),
                from_board,
                from_connector,
                from_pin: w.from_pin.clone(),
                to_port: w.to_port.clone(),
                to_board,
                to_connector,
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
            id: input.id.to_owned(),
            name: input.name.to_owned(),
            sleeve: input.sleeve.map(str::to_owned),
            wires,
            total_wire_length_mm,
        })
    }
}

fn polyline_length(pts: &[Point3]) -> f64 {
    pts.windows(2).map(|seg| len3(sub3(seg[1], seg[0]))).sum()
}
