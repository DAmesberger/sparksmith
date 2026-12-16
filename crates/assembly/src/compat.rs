//! Semantic port compatibility validator, clocking/keying checks, and
//! automatic 3D geometric contact pairing for v2 multi-board assemblies.
use crate::erc::FindingSeverity;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::interface::package::{PlacedPort, PlacedPortContact};
use sparksmith_core::library::port::{
    ContactSide, EntryOrientation, Keying, MatingPort, PortGender, PortInterface,
};
use sparksmith_core::units::{Angle, Nm};

/// Default 3D coincidence tolerance for `PinMapMode::AutoFromGeometry` (mm).
pub const DEFAULT_CONTACT_MATCH_TOLERANCE_MM: f64 = 0.15;

/// Pitch matching tolerance in nanometres (10 µm).
const PITCH_TOLERANCE_NM: i64 = 10_000;

/// Clocking angle matching tolerance in millidegrees (0.01°).
const CLOCKING_TOLERANCE_MDEG: i32 = 10;

/// Context under which two mating ports are being checked for compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CompatibilityMode {
    /// Mechanical mate between two ports (e.g. standoff↔hole, mezzanine, header).
    MechanicalMate { clocking_mdeg: Angle },
    /// Direct electrical + mechanical mate (e.g. B2B header↔socket, mezzanine).
    DirectMate { clocking_mdeg: Angle },
    /// Flat flex cable (FFC/FPC) jumper bridging two FFC/FPC ports.
    FlexInterconnect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cable_thickness_nm: Option<Nm>,
    },
    /// Multi-conductor cable / wire harness terminating at two ports.
    CableHarness,
}

/// One diagnostic issue produced by [`check_port_compatibility`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompatibilityIssue {
    pub code: String,
    pub severity: FindingSeverity,
    pub message: String,
}

/// Result of checking whether two mating ports are semantically compatible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompatibilityReport {
    pub compatible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<CompatibilityIssue>,
    /// Suggested seated axial offset (mm) along port A's `+mating_axis`
    /// (`-(engagement_a + engagement_b)` for directly mated connectors, `0.0`
    /// for flush mechanical mates).
    pub seated_axial_offset_mm: f64,
}

impl CompatibilityReport {
    fn ok(seated_axial_offset_mm: f64) -> Self {
        Self {
            compatible: true,
            issues: Vec::new(),
            seated_axial_offset_mm,
        }
    }

    fn push_error(&mut self, code: &str, message: String) {
        self.compatible = false;
        self.issues.push(CompatibilityIssue {
            code: code.to_owned(),
            severity: FindingSeverity::Error,
            message,
        });
    }

    fn push_warning(&mut self, code: &str, message: String) {
        self.issues.push(CompatibilityIssue {
            code: code.to_owned(),
            severity: FindingSeverity::Warning,
            message,
        });
    }
}

/// Extracted FFC/FPC port interface parameters from a [`PortInterface::FfcFpc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfcPortParams {
    pub pitch_nm: Nm,
    pub positions: u32,
    pub contact_side: ContactSide,
    pub cable_thickness_min_nm: Nm,
    pub cable_thickness_max_nm: Nm,
    pub entry: EntryOrientation,
}

impl FfcPortParams {
    pub fn from_interface(interface: &PortInterface) -> Option<Self> {
        match interface {
            PortInterface::FfcFpc {
                pitch_nm,
                positions,
                contact_side,
                cable_thickness_min_nm,
                cable_thickness_max_nm,
                entry,
            } => Some(Self {
                pitch_nm: *pitch_nm,
                positions: *positions,
                contact_side: *contact_side,
                cable_thickness_min_nm: *cable_thickness_min_nm,
                cable_thickness_max_nm: *cable_thickness_max_nm,
                entry: *entry,
            }),
            _ => None,
        }
    }
}

/// Validate semantic compatibility between two package-level [`MatingPort`]s.
pub fn check_port_compatibility(
    a: &MatingPort,
    b: &MatingPort,
    mode: CompatibilityMode,
) -> CompatibilityReport {
    check_interface_compatibility(
        &a.name,
        &a.interface,
        &a.keying,
        a.engagement_nm.to_mm_f64(),
        &b.name,
        &b.interface,
        &b.keying,
        b.engagement_nm.to_mm_f64(),
        mode,
    )
}

/// Validate semantic compatibility between two placed board/mechanical [`PlacedPort`]s.
pub fn check_placed_port_compatibility(
    a: &PlacedPort,
    b: &PlacedPort,
    mode: CompatibilityMode,
) -> CompatibilityReport {
    check_interface_compatibility(
        &a.name,
        &a.interface,
        &a.keying,
        a.engagement_mm,
        &b.name,
        &b.interface,
        &b.keying,
        b.engagement_mm,
        mode,
    )
}

/// Whether a `Coaxial` mate between these two port interfaces represents a
/// seated axial shoulder contact (SolidCraft `Revolute`, 1 DOF spin) rather
/// than an unseated sliding shaft/hole (SolidCraft `Cylindrical`, 2 DOF).
pub fn is_coaxial_seated(a: &PortInterface, b: &PortInterface) -> bool {
    matches!(
        (a, b),
        (
            PortInterface::ThreadedFastener { .. },
            PortInterface::ClearanceHole { .. } | PortInterface::ThreadedFastener { .. }
        ) | (
            PortInterface::ClearanceHole { .. },
            PortInterface::ThreadedFastener { .. }
        )
    )
}

/// Canonical `PortInterface::Custom` family for synthetic planar face frames
/// (`PortRef::FaceFrame`).
pub const FACE_FRAME_PORT_FAMILY: &str = "face_frame";

/// Canonical `PortInterface::Custom` family for SolidCraft `NamedOrigin`
/// mechanical datums (`PortRef::Mechanical`).
pub const MECHANICAL_DATUM_PORT_FAMILY: &str = "mechanical_datum";

fn is_planar_datum_port(iface: &PortInterface) -> bool {
    matches!(
        iface,
        PortInterface::Custom {
            family,
            gender: PortGender::Neutral,
            ..
        } if family.eq_ignore_ascii_case(FACE_FRAME_PORT_FAMILY)
            || family.eq_ignore_ascii_case(MECHANICAL_DATUM_PORT_FAMILY)
    )
}

/// Compute the seated axial offset (mm) along port A's `+mating_axis` for two
/// directly mated ports, excluding any user `mate.offset_nm`.
pub fn seated_axial_offset_mm(
    a: &PortInterface,
    engagement_a_mm: f64,
    b: &PortInterface,
    engagement_b_mm: f64,
) -> f64 {
    if is_planar_datum_port(a) || is_planar_datum_port(b) {
        return 0.0;
    }
    match (a, b) {
        (PortInterface::ThreadedFastener { .. }, PortInterface::ClearanceHole { .. })
        | (PortInterface::ClearanceHole { .. }, PortInterface::ThreadedFastener { .. })
        | (PortInterface::ClearanceHole { .. }, PortInterface::ClearanceHole { .. }) => 0.0,
        _ => -(engagement_a_mm.max(0.0) + engagement_b_mm.max(0.0)),
    }
}

/// Whether `keying` permits a mate clocked by `clocking_mdeg` around `mating_axis`.
pub fn keying_allows(keying: &Keying, clocking_mdeg: Angle) -> bool {
    let norm = normalize_angle_mdeg(clocking_mdeg.millidegrees());
    match keying {
        Keying::FreeRotation => true,
        Keying::Polarized => angle_diff_mdeg(norm, 0) <= CLOCKING_TOLERANCE_MDEG,
        Keying::Symmetric180 => {
            angle_diff_mdeg(norm, 0) <= CLOCKING_TOLERANCE_MDEG
                || angle_diff_mdeg(norm, 180_000) <= CLOCKING_TOLERANCE_MDEG
        }
        Keying::Discrete(allowed) => allowed.iter().any(|a| {
            angle_diff_mdeg(norm, normalize_angle_mdeg(a.millidegrees())) <= CLOCKING_TOLERANCE_MDEG
        }),
    }
}

/// Automatically pair geometrically coincident 3D electrical contacts between
/// two placed ports after applying each board's solved assembly transform.
///
/// Returns deterministically ordered `(contact_a, contact_b)` pairs whose
/// assembly-space Euclidean separation is `<= tolerance_mm` (default 0.15 mm).
/// Each contact participates in at most one pair (closest-first greedy 1:1 matching).
pub fn match_contacts_by_geometry(
    contacts_a: &[PlacedPortContact],
    contacts_b: &[PlacedPortContact],
    tf_a: &Transform3,
    tf_b: &Transform3,
    tolerance_mm: f64,
) -> Vec<(PlacedPortContact, PlacedPortContact)> {
    let tol = tolerance_mm.max(0.0);
    let tol_sq = tol * tol;

    let pos_a: Vec<[f64; 3]> = contacts_a
        .iter()
        .map(|c| tf_a.apply(c.position_mm))
        .collect();
    let pos_b: Vec<[f64; 3]> = contacts_b
        .iter()
        .map(|c| tf_b.apply(c.position_mm))
        .collect();

    let mut candidates: Vec<(f64, usize, usize)> = Vec::new();
    for (ia, pa) in pos_a.iter().enumerate() {
        for (ib, pb) in pos_b.iter().enumerate() {
            let dx = pa[0] - pb[0];
            let dy = pa[1] - pb[1];
            let dz = pa[2] - pb[2];
            let d2 = dx * dx + dy * dy + dz * dz;
            if d2 <= tol_sq + 1e-12 {
                candidates.push((d2, ia, ib));
            }
        }
    }

    candidates.sort_by(|x, y| {
        x.0.total_cmp(&y.0)
            .then_with(|| contacts_a[x.1].index.cmp(&contacts_a[y.1].index))
            .then_with(|| contacts_b[x.2].index.cmp(&contacts_b[y.2].index))
    });

    let mut used_a = vec![false; contacts_a.len()];
    let mut used_b = vec![false; contacts_b.len()];
    let mut pairs = Vec::new();
    for (_, ia, ib) in candidates {
        if !used_a[ia] && !used_b[ib] {
            used_a[ia] = true;
            used_b[ib] = true;
            pairs.push((contacts_a[ia].clone(), contacts_b[ib].clone()));
        }
    }

    pairs.sort_by_key(|(ca, cb)| (ca.index, cb.index));
    pairs
}

#[allow(clippy::too_many_arguments)]
fn check_interface_compatibility(
    name_a: &str,
    if_a: &PortInterface,
    keying_a: &Keying,
    engagement_a_mm: f64,
    name_b: &str,
    if_b: &PortInterface,
    keying_b: &Keying,
    engagement_b_mm: f64,
    mode: CompatibilityMode,
) -> CompatibilityReport {
    let seated_offset = seated_axial_offset_mm(if_a, engagement_a_mm, if_b, engagement_b_mm);
    let mut report = CompatibilityReport::ok(seated_offset);

    if let CompatibilityMode::CableHarness = mode {
        // Cable harnesses can bridge any two electrical connector ports.
        let is_electrical_port = |iface: &PortInterface| {
            matches!(
                iface,
                PortInterface::WireToBoard { .. }
                    | PortInterface::PinHeader { .. }
                    | PortInterface::Mezzanine { .. }
                    | PortInterface::PanelIo { .. }
                    | PortInterface::Custom { .. }
            )
        };
        if !is_electrical_port(if_a) {
            report.push_error(
                "compat.invalid_harness_port",
                format!(
                    "Port '{name_a}' ({}) cannot terminate a cable harness wire",
                    interface_kind_label(if_a)
                ),
            );
        }
        if !is_electrical_port(if_b) {
            report.push_error(
                "compat.invalid_harness_port",
                format!(
                    "Port '{name_b}' ({}) cannot terminate a cable harness wire",
                    interface_kind_label(if_b)
                ),
            );
        }
        return report;
    }

    if matches!(mode, CompatibilityMode::MechanicalMate { .. })
        && (is_planar_datum_port(if_a) || is_planar_datum_port(if_b))
    {
        check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        return report;
    }

    match (if_a, if_b) {
        (
            PortInterface::FfcFpc {
                pitch_nm: pitch_a,
                positions: pos_a,
                cable_thickness_min_nm: min_a,
                cable_thickness_max_nm: max_a,
                ..
            },
            PortInterface::FfcFpc {
                pitch_nm: pitch_b,
                positions: pos_b,
                cable_thickness_min_nm: min_b,
                cable_thickness_max_nm: max_b,
                ..
            },
        ) => {
            if !matches!(mode, CompatibilityMode::FlexInterconnect { .. }) {
                report.push_error(
                    "compat.ffc_requires_flex_interconnect",
                    format!(
                        "FFC/FPC ports '{name_a}' and '{name_b}' cannot mate directly; connect them with a FlexInterconnect"
                    ),
                );
            }
            if (pitch_a.get() - pitch_b.get()).abs() > PITCH_TOLERANCE_NM {
                report.push_error(
                    "compat.pitch_mismatch",
                    format!(
                        "FFC pitch mismatch: '{name_a}' is {:.3} mm vs '{name_b}' {:.3} mm",
                        pitch_a.to_mm_f64(),
                        pitch_b.to_mm_f64()
                    ),
                );
            }
            if pos_a != pos_b {
                report.push_error(
                    "compat.positions_mismatch",
                    format!(
                        "FFC position count mismatch: '{name_a}' has {pos_a} positions vs '{name_b}' {pos_b}"
                    ),
                );
            }
            if let CompatibilityMode::FlexInterconnect {
                cable_thickness_nm: Some(thick),
            } = mode
            {
                if thick < *min_a || thick > *max_a {
                    report.push_error(
                        "compat.ffc_thickness_out_of_range",
                        format!(
                            "FFC cable thickness {:.3} mm is outside '{name_a}' supported range [{:.3}, {:.3}] mm",
                            thick.to_mm_f64(),
                            min_a.to_mm_f64(),
                            max_a.to_mm_f64()
                        ),
                    );
                }
                if thick < *min_b || thick > *max_b {
                    report.push_error(
                        "compat.ffc_thickness_out_of_range",
                        format!(
                            "FFC cable thickness {:.3} mm is outside '{name_b}' supported range [{:.3}, {:.3}] mm",
                            thick.to_mm_f64(),
                            min_b.to_mm_f64(),
                            max_b.to_mm_f64()
                        ),
                    );
                }
            }
        }
        (
            PortInterface::PinHeader {
                pitch_nm: pitch_a,
                row_pitch_nm: rp_a,
                rows: rows_a,
                columns: cols_a,
                gender: gender_a,
                ..
            },
            PortInterface::PinHeader {
                pitch_nm: pitch_b,
                row_pitch_nm: rp_b,
                rows: rows_b,
                columns: cols_b,
                gender: gender_b,
                ..
            },
        ) => {
            if matches!(mode, CompatibilityMode::FlexInterconnect { .. }) {
                report.push_error(
                    "compat.wrong_connection_mode",
                    format!("PinHeader ports '{name_a}' and '{name_b}' require DirectMate, not FlexInterconnect"),
                );
            }
            check_gender_pair(name_a, *gender_a, name_b, *gender_b, false, &mut report);
            if (pitch_a.get() - pitch_b.get()).abs() > PITCH_TOLERANCE_NM {
                report.push_error(
                    "compat.pitch_mismatch",
                    format!(
                        "PinHeader pitch mismatch: '{name_a}' is {:.3} mm vs '{name_b}' {:.3} mm",
                        pitch_a.to_mm_f64(),
                        pitch_b.to_mm_f64()
                    ),
                );
            }
            if rows_a != rows_b || cols_a != cols_b {
                report.push_error(
                    "compat.positions_mismatch",
                    format!(
                        "PinHeader grid mismatch: '{name_a}' is {rows_a}×{cols_a} vs '{name_b}' {rows_b}×{cols_b}"
                    ),
                );
            }
            if *rows_a > 1
                && *rows_b > 1
                && let (Some(a_rp), Some(b_rp)) = (rp_a, rp_b)
                && (a_rp.get() - b_rp.get()).abs() > PITCH_TOLERANCE_NM
            {
                report.push_error(
                    "compat.row_pitch_mismatch",
                    format!(
                        "PinHeader row pitch mismatch: '{name_a}' is {:.3} mm vs '{name_b}' {:.3} mm",
                        a_rp.to_mm_f64(),
                        b_rp.to_mm_f64()
                    ),
                );
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::Mezzanine {
                family: fam_a,
                pitch_nm: pitch_a,
                positions: pos_a,
                rows: rows_a,
                gender: gender_a,
                ..
            },
            PortInterface::Mezzanine {
                family: fam_b,
                pitch_nm: pitch_b,
                positions: pos_b,
                rows: rows_b,
                gender: gender_b,
                ..
            },
        ) => {
            if matches!(mode, CompatibilityMode::FlexInterconnect { .. }) {
                report.push_error(
                    "compat.wrong_connection_mode",
                    format!("Mezzanine ports '{name_a}' and '{name_b}' require DirectMate, not FlexInterconnect"),
                );
            }
            if !fam_a.trim().eq_ignore_ascii_case(fam_b.trim()) {
                report.push_error(
                    "compat.family_mismatch",
                    format!("Mezzanine family mismatch: '{fam_a}' vs '{fam_b}'"),
                );
            }
            check_gender_pair(name_a, *gender_a, name_b, *gender_b, false, &mut report);
            if (pitch_a.get() - pitch_b.get()).abs() > PITCH_TOLERANCE_NM {
                report.push_error(
                    "compat.pitch_mismatch",
                    format!(
                        "Mezzanine pitch mismatch: '{name_a}' is {:.3} mm vs '{name_b}' {:.3} mm",
                        pitch_a.to_mm_f64(),
                        pitch_b.to_mm_f64()
                    ),
                );
            }
            if pos_a != pos_b || rows_a != rows_b {
                report.push_error(
                    "compat.positions_mismatch",
                    format!(
                        "Mezzanine layout mismatch: '{name_a}' is {pos_a}p/{rows_a}r vs '{name_b}' {pos_b}p/{rows_b}r"
                    ),
                );
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::WireToBoard {
                family: fam_a,
                pitch_nm: pitch_a,
                positions: pos_a,
                gender: gender_a,
                ..
            },
            PortInterface::WireToBoard {
                family: fam_b,
                pitch_nm: pitch_b,
                positions: pos_b,
                gender: gender_b,
                ..
            },
        ) => {
            if matches!(mode, CompatibilityMode::FlexInterconnect { .. }) {
                report.push_error(
                    "compat.wrong_connection_mode",
                    format!(
                        "WireToBoard ports '{name_a}' and '{name_b}' cannot use FlexInterconnect"
                    ),
                );
            }
            if !fam_a.trim().eq_ignore_ascii_case(fam_b.trim()) {
                report.push_error(
                    "compat.family_mismatch",
                    format!("WireToBoard family mismatch: '{fam_a}' vs '{fam_b}'"),
                );
            }
            check_gender_pair(name_a, *gender_a, name_b, *gender_b, false, &mut report);
            if (pitch_a.get() - pitch_b.get()).abs() > PITCH_TOLERANCE_NM {
                report.push_error(
                    "compat.pitch_mismatch",
                    format!(
                        "WireToBoard pitch mismatch: '{name_a}' is {:.3} mm vs '{name_b}' {:.3} mm",
                        pitch_a.to_mm_f64(),
                        pitch_b.to_mm_f64()
                    ),
                );
            }
            if pos_a != pos_b {
                report.push_error(
                    "compat.positions_mismatch",
                    format!(
                        "WireToBoard position count mismatch: '{name_a}' has {pos_a} vs '{name_b}' {pos_b}"
                    ),
                );
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::ThreadedFastener {
                thread,
                outer_diameter_nm,
                ..
            },
            PortInterface::ClearanceHole { diameter_nm, .. },
        ) => {
            check_fastener_vs_hole(
                name_a,
                thread,
                *outer_diameter_nm,
                name_b,
                *diameter_nm,
                &mut report,
            );
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::ClearanceHole { diameter_nm, .. },
            PortInterface::ThreadedFastener {
                thread,
                outer_diameter_nm,
                ..
            },
        ) => {
            check_fastener_vs_hole(
                name_b,
                thread,
                *outer_diameter_nm,
                name_a,
                *diameter_nm,
                &mut report,
            );
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::ThreadedFastener {
                thread: t_a,
                gender: g_a,
                ..
            },
            PortInterface::ThreadedFastener {
                thread: t_b,
                gender: g_b,
                ..
            },
        ) => {
            check_gender_pair(name_a, *g_a, name_b, *g_b, false, &mut report);
            if !t_a.trim().eq_ignore_ascii_case(t_b.trim()) {
                report.push_error(
                    "compat.thread_mismatch",
                    format!("Thread mismatch: '{name_a}' ({t_a}) vs '{name_b}' ({t_b})"),
                );
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (PortInterface::ClearanceHole { .. }, PortInterface::ClearanceHole { .. }) => {
            if !matches!(mode, CompatibilityMode::MechanicalMate { .. }) {
                report.push_error(
                    "compat.mechanical_only_port",
                    format!(
                        "ClearanceHole ports '{name_a}' and '{name_b}' support MechanicalMate only"
                    ),
                );
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::AlignmentFeature {
                diameter_nm: d_a,
                gender: g_a,
            },
            PortInterface::AlignmentFeature {
                diameter_nm: d_b,
                gender: g_b,
            },
        ) => {
            check_gender_pair(name_a, *g_a, name_b, *g_b, false, &mut report);
            match (*g_a, *g_b) {
                (PortGender::Male, PortGender::Female) if *d_a > *d_b => {
                    report.push_error(
                        "compat.alignment_diameter_mismatch",
                        format!(
                            "Alignment pin '{name_a}' ({:.3} mm) exceeds alignment hole '{name_b}' ({:.3} mm)",
                            d_a.to_mm_f64(),
                            d_b.to_mm_f64()
                        ),
                    );
                }
                (PortGender::Female, PortGender::Male) if *d_b > *d_a => {
                    report.push_error(
                        "compat.alignment_diameter_mismatch",
                        format!(
                            "Alignment pin '{name_b}' ({:.3} mm) exceeds alignment hole '{name_a}' ({:.3} mm)",
                            d_b.to_mm_f64(),
                            d_a.to_mm_f64()
                        ),
                    );
                }
                _ => {}
            }
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::PanelIo {
                standard: s_a,
                gender: g_a,
            },
            PortInterface::PanelIo {
                standard: s_b,
                gender: g_b,
            },
        ) => {
            if !s_a.trim().eq_ignore_ascii_case(s_b.trim()) {
                report.push_error(
                    "compat.standard_mismatch",
                    format!("PanelIo standard mismatch: '{s_a}' vs '{s_b}'"),
                );
            }
            check_gender_pair(name_a, *g_a, name_b, *g_b, true, &mut report);
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        (
            PortInterface::Custom {
                family: f_a,
                gender: g_a,
                ..
            },
            PortInterface::Custom {
                family: f_b,
                gender: g_b,
                ..
            },
        ) => {
            if !f_a.trim().eq_ignore_ascii_case(f_b.trim()) {
                report.push_error(
                    "compat.family_mismatch",
                    format!("Custom port family mismatch: '{f_a}' vs '{f_b}'"),
                );
            }
            check_gender_pair(name_a, *g_a, name_b, *g_b, true, &mut report);
            check_clocking(name_a, keying_a, name_b, keying_b, mode, &mut report);
        }
        _ => {
            report.push_error(
                "compat.interface_mismatch",
                format!(
                    "Incompatible port interfaces: '{name_a}' ({}) cannot mate with '{name_b}' ({})",
                    interface_kind_label(if_a),
                    interface_kind_label(if_b)
                ),
            );
        }
    }

    report
}

fn check_fastener_vs_hole(
    fastener_name: &str,
    thread: &str,
    outer_diameter_nm: Nm,
    hole_name: &str,
    hole_diameter_nm: Nm,
    report: &mut CompatibilityReport,
) {
    if outer_diameter_nm > hole_diameter_nm {
        report.push_error(
            "compat.fastener_hole_too_small",
            format!(
                "Fastener '{fastener_name}' ({thread}, OD {:.2} mm) exceeds clearance hole '{hole_name}' ({:.2} mm)",
                outer_diameter_nm.to_mm_f64(),
                hole_diameter_nm.to_mm_f64()
            ),
        );
    } else if hole_diameter_nm.get() - outer_diameter_nm.get() < 50_000 {
        report.push_warning(
            "compat.fastener_tight_clearance",
            format!(
                "Fastener '{fastener_name}' ({thread}, OD {:.2} mm) has very tight clearance in hole '{hole_name}' ({:.2} mm)",
                outer_diameter_nm.to_mm_f64(),
                hole_diameter_nm.to_mm_f64()
            ),
        );
    }
}

fn check_gender_pair(
    name_a: &str,
    a: PortGender,
    name_b: &str,
    b: PortGender,
    allow_neutral: bool,
    report: &mut CompatibilityReport,
) {
    let ok = match (a, b) {
        (PortGender::Male, PortGender::Female)
        | (PortGender::Female, PortGender::Male)
        | (PortGender::Hermaphroditic, PortGender::Hermaphroditic) => true,
        (PortGender::Neutral, _) | (_, PortGender::Neutral) => allow_neutral,
        _ => false,
    };
    if !ok {
        report.push_error(
            "compat.gender_mismatch",
            format!(
                "Incompatible port genders: '{name_a}' ({a:?}) cannot mate with '{name_b}' ({b:?})"
            ),
        );
    }
}

fn check_clocking(
    name_a: &str,
    keying_a: &Keying,
    name_b: &str,
    keying_b: &Keying,
    mode: CompatibilityMode,
    report: &mut CompatibilityReport,
) {
    let clocking = match mode {
        CompatibilityMode::MechanicalMate { clocking_mdeg }
        | CompatibilityMode::DirectMate { clocking_mdeg } => clocking_mdeg,
        CompatibilityMode::FlexInterconnect { .. } | CompatibilityMode::CableHarness => return,
    };
    if !keying_allows(keying_a, clocking) {
        report.push_error(
            "compat.keying_clocking_invalid",
            format!(
                "Clocking {:.2}° is not permitted by '{name_a}' keying ({keying_a:?})",
                clocking.to_degrees_f64()
            ),
        );
    }
    if !keying_allows(keying_b, clocking) {
        report.push_error(
            "compat.keying_clocking_invalid",
            format!(
                "Clocking {:.2}° is not permitted by '{name_b}' keying ({keying_b:?})",
                clocking.to_degrees_f64()
            ),
        );
    }
}

fn interface_kind_label(iface: &PortInterface) -> &'static str {
    match iface {
        PortInterface::FfcFpc { .. } => "FfcFpc",
        PortInterface::PinHeader { .. } => "PinHeader",
        PortInterface::Mezzanine { .. } => "Mezzanine",
        PortInterface::WireToBoard { .. } => "WireToBoard",
        PortInterface::PanelIo { .. } => "PanelIo",
        PortInterface::ThreadedFastener { .. } => "ThreadedFastener",
        PortInterface::ClearanceHole { .. } => "ClearanceHole",
        PortInterface::AlignmentFeature { .. } => "AlignmentFeature",
        PortInterface::Custom { .. } => "Custom",
    }
}

fn normalize_angle_mdeg(mdeg: i32) -> i32 {
    mdeg.rem_euclid(360_000)
}

fn angle_diff_mdeg(a: i32, b: i32) -> i32 {
    let d = (a - b).abs();
    d.min(360_000 - d)
}
