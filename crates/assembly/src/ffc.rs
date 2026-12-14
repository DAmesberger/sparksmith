//! FFC/FPC flat-flex ribbon contact-side pin mapping and parametric 3D
//! bend-radius / minimum length solver.
use crate::mates::ResolvedAssembly;
use crate::model::{ContactSide, FfcCableType, FfcRibbonLink};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// Resolved electrical pin ordering across an FFC/FPC ribbon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FfcPinOrder {
    /// Pin 1 on Connector A maps to Pin 1 on Connector B (`i -> i`).
    Straight,
    /// Pin 1 on Connector A maps to Pin N on Connector B (`i -> N + 1 - i`).
    Flipped,
}

/// Geometric fold topology inferred from the 3D connector exit vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FfcFoldTopology {
    /// Coplanar / facing connectors with straight or shallow S-bend span.
    StraightOrSBend,
    /// Stacked / parallel connectors opening the same direction (180° U-fold).
    UFold180,
    /// Orthogonal / 90° L-bend between right-angle boards.
    LBend90,
}

/// Complete resolved electrical & geometric solution for one [`FfcRibbonLink`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedFfc {
    pub id: String,
    pub pin_count: u32,
    pub pitch_mm: f64,
    pub cable_type: FfcCableType,
    pub contact_side_a: ContactSide,
    pub contact_side_b: ContactSide,
    pub fold_topology: FfcFoldTopology,
    /// Whether the cable requires a 180° roll/twist along its length for its
    /// exposed contacts to meet Connector B's contacts.
    pub contact_roll_required: bool,
    pub pin_order: FfcPinOrder,
    /// Deterministic pin-number mapping `(pin_a_1based, pin_b_1based)`.
    pub pin_pairs: Vec<(u32, u32)>,
    /// Straight-line Euclidean distance between connector anchors (mm).
    pub span_mm: f64,
    /// Effective geometric bend radius forced by the 3D mate positions (mm),
    /// or `None` when the ribbon lies completely flat with no bend.
    pub effective_bend_radius_mm: Option<f64>,
    /// Manufacturer minimum bend radius (mm).
    pub min_bend_radius_mm: f64,
    /// Computed minimum required cut length including fold arc + slack (mm).
    pub min_required_length_mm: f64,
    /// Nominal / ordered length (mm), or `min_required_length_mm` if unspecified.
    pub effective_length_mm: f64,
    /// Human-readable engineering explanation of the contact-side & fold resolution.
    pub explanation: String,
}

impl ResolvedFfc {
    /// Resolve pin mapping, fold topology, bend radius, and required length for
    /// `link` from the solved 3D assembly frames.
    pub fn resolve(
        link: &FfcRibbonLink,
        assembly: &ResolvedAssembly,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<Self, String> {
        let a = assembly.connector_frame(&link.board_a, &link.connector_a, projects)?;
        let b = assembly.connector_frame(&link.board_b, &link.connector_b, projects)?;

        let fa = &a.frame_in_board;
        let fb = &b.frame_in_board;

        let exit_a = normalize(fa.apply_vector([1.0, 0.0, 0.0]));
        let exit_b = normalize(fb.apply_vector([1.0, 0.0, 0.0]));
        let pin_axis_a = normalize(fa.apply_vector([0.0, 1.0, 0.0]));
        let pin_axis_b = normalize(fb.apply_vector([0.0, 1.0, 0.0]));
        let z_a = normalize(fa.apply_vector([0.0, 0.0, 1.0]));
        let z_b = normalize(fb.apply_vector([0.0, 0.0, 1.0]));

        let contact_a = match link.contact_side_a {
            ContactSide::TopContact => z_a,
            ContactSide::BottomContact => neg(z_a),
        };
        let contact_b = match link.contact_side_b {
            ContactSide::TopContact => z_b,
            ContactSide::BottomContact => neg(z_b),
        };

        // 1. Fold topology from 3D connector exit axes.
        let exit_dot = dot(exit_a, exit_b);
        let z_dot = dot(z_a, z_b).abs();
        let fold_topology = if z_dot < 0.35 {
            FfcFoldTopology::LBend90
        } else if exit_dot > 0.35 {
            FfcFoldTopology::UFold180
        } else {
            FfcFoldTopology::StraightOrSBend
        };

        // 2. Propagate ribbon face normal from End A to End B without rolling.
        let face_at_b = match fold_topology {
            FfcFoldTopology::StraightOrSBend => contact_a,
            FfcFoldTopology::UFold180 => neg(contact_a),
            FfcFoldTopology::LBend90 => {
                // 90° bend rotates contact normal around the lateral pin axis
                // toward Connector B's normal plane; preserve sign relative to B's Z.
                if dot(contact_a, exit_b) >= 0.0 {
                    z_b
                } else {
                    neg(z_b)
                }
            }
        };

        // Apply Type-A (same-side) vs Type-D (opposite-side) contact placement.
        let arrived_contact = match link.cable_type {
            FfcCableType::SameSideTypeA => face_at_b,
            FfcCableType::OppositeSideTypeD => neg(face_at_b),
        };

        let contact_roll_required = dot(arrived_contact, contact_b) < 0.0;
        let arrived_pin_axis = if contact_roll_required {
            neg(pin_axis_a)
        } else {
            pin_axis_a
        };

        let pin_order = if dot(arrived_pin_axis, pin_axis_b) >= 0.0 {
            FfcPinOrder::Straight
        } else {
            FfcPinOrder::Flipped
        };

        let n = link.pin_count;
        let pin_pairs: Vec<(u32, u32)> = (1..=n)
            .map(|i| match pin_order {
                FfcPinOrder::Straight => (i, i),
                FfcPinOrder::Flipped => (i, n + 1 - i),
            })
            .collect();

        // 3. 3D span, effective bend radius, and minimum cut length.
        let d = [
            fb.translation[0] - fa.translation[0],
            fb.translation[1] - fa.translation[1],
            fb.translation[2] - fa.translation[2],
        ];
        let span_mm = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        // Decompose displacement along board A's normal (out-of-plane Z step)
        // and in-plane distance.
        let dz = dot(d, z_a).abs();
        let d_in_plane = (span_mm * span_mm - dz * dz).max(0.0).sqrt();
        let min_bend_radius_mm = link.min_bend_radius_nm.to_mm_f64();
        let slack_mm = link.slack_nm.to_mm_f64();

        let (effective_bend_radius_mm, fold_arc_mm) = match fold_topology {
            FfcFoldTopology::UFold180 => {
                // U-fold between parallel planes separated by dz: semicircle radius = dz / 2.
                let r = dz * 0.5;
                let arc = std::f64::consts::PI * r.max(min_bend_radius_mm);
                (Some(r), arc)
            }
            FfcFoldTopology::LBend90 => {
                // 90° bend: available bend radius bounded by min(d_in_plane, dz).
                let r = d_in_plane.min(dz).max(0.0);
                let arc = 0.5 * std::f64::consts::PI * r.max(min_bend_radius_mm);
                (Some(r), arc)
            }
            FfcFoldTopology::StraightOrSBend => {
                if dz > 0.25 {
                    // S-bend spanning in-plane distance `d_in_plane` with height step `dz`:
                    // two opposite circular arcs of radius R satisfy (d_in_plane/2)^2 + (dz/2)^2 = 2 * R * (dz/2)
                    // => R = (d_in_plane^2 + dz^2) / (4 * dz).
                    let r = (d_in_plane * d_in_plane + dz * dz) / (4.0 * dz);
                    let arc_extra = (span_mm * 0.1).max(0.5 * dz);
                    (Some(r), arc_extra)
                } else {
                    (None, 0.0)
                }
            }
        };

        let base_run_mm = match fold_topology {
            FfcFoldTopology::UFold180 => d_in_plane + fold_arc_mm,
            FfcFoldTopology::LBend90 => {
                (d_in_plane + dz - effective_bend_radius_mm.unwrap_or(0.0)).max(span_mm)
                    + fold_arc_mm * 0.5
            }
            FfcFoldTopology::StraightOrSBend => span_mm + fold_arc_mm,
        };
        let min_required_length_mm = base_run_mm + slack_mm;
        let effective_length_mm = link
            .nominal_length_nm
            .map_or(min_required_length_mm, |l| l.to_mm_f64());

        let cable_label = match link.cable_type {
            FfcCableType::SameSideTypeA => "Type-A (same-side)",
            FfcCableType::OppositeSideTypeD => "Type-D (opposite-side)",
        };
        let side_label = |s: ContactSide| match s {
            ContactSide::TopContact => "top contact",
            ContactSide::BottomContact => "bottom contact",
        };
        let fold_label = match fold_topology {
            FfcFoldTopology::UFold180 => "180° U-fold",
            FfcFoldTopology::LBend90 => "90° L-bend",
            FfcFoldTopology::StraightOrSBend => "straight / S-bend",
        };
        let order_label = match pin_order {
            FfcPinOrder::Straight => "Straight (Pin 1 → Pin 1)".to_owned(),
            FfcPinOrder::Flipped => format!("Reversed (Pin 1 → Pin {n})"),
        };
        let twist_note = if contact_roll_required {
            ", twist required"
        } else {
            ""
        };
        let explanation = format!(
            "{cable_label} · {} → {}, {fold_label}{twist_note} · {order_label}",
            side_label(link.contact_side_a),
            side_label(link.contact_side_b),
        );

        Ok(Self {
            id: link.id.clone(),
            pin_count: n,
            pitch_mm: link.pitch_nm.to_mm_f64(),
            cable_type: link.cable_type,
            contact_side_a: link.contact_side_a,
            contact_side_b: link.contact_side_b,
            fold_topology,
            contact_roll_required,
            pin_order,
            pin_pairs,
            span_mm,
            effective_bend_radius_mm,
            min_bend_radius_mm,
            min_required_length_mm,
            effective_length_mm,
            explanation,
        })
    }
}

fn dot(a: Point3, b: Point3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn neg(v: Point3) -> Point3 {
    [-v[0], -v[1], -v[2]]
}

fn normalize(v: Point3) -> Point3 {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-12 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 0.0]
    }
}
