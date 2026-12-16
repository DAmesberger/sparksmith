//! Part-owned mating ports: typed 3D mating frames, semantic compatibility
//! interfaces, per-contact terminal coordinates and engagement keepouts
//! stored on [`PackageDefinition`](super::PackageDefinition).
//!
//! Frame convention (universal across every connector and fastener family):
//! - `origin_nm`: exact mating reference point (ZIF slot mouth centre, header
//!   mating plane centre, standoff face centre, or board hole surface centre).
//! - `mating_axis` (+Z): outward mating / cable-exit / stud-extension unit
//!   vector. When two ports mate directly, their `mating_axis` vectors face
//!   opposite directions (`z_a · z_b = -1`).
//! - `index_axis` (+X): pin-1 → pin-N or keying reference unit vector,
//!   perpendicular to `mating_axis`.
//! - `normal_axis` (+Y = `mating_axis × index_axis`): contact-side /
//!   ribbon-normal / row-2 direction, forming a right-handed basis
//!   `(index_axis, normal_axis, mating_axis)`.
use super::MAX_LABEL;
use super::datum::{DIRECTION_TOLERANCE, DatumName, MAX_DATUM_NAME};
use super::package::PackageTerminal;
use crate::ids::PackageTerminalId;
use crate::units::{Angle, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Most mating ports one package may declare.
pub const MAX_PACKAGE_PORTS: usize = 32;
/// Most electrical contacts one mating port may declare.
pub const MAX_PORT_CONTACTS: usize = super::MAX_PACKAGE_TERMINALS;
/// Most discrete clocking angles one port keying may list.
pub const MAX_KEYING_ANGLES: usize = 64;
/// Most custom parameters one `PortInterface::Custom` may carry.
pub const MAX_CUSTOM_PARAMS: usize = 64;

/// Where a package mating port came from.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum PortOrigin {
    /// Authored or edited by a person or agent.
    #[default]
    Authored,
    /// Emitted by a parametric generator module.
    Generator,
    /// Derived from a SolidCraft part file.
    PartFile,
}

/// Canonical 3D coordinate frame of a mating port in package model coordinates.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PortFrame {
    pub origin_nm: [Nm; 3],
    pub mating_axis: [f64; 3],
    pub index_axis: [f64; 3],
}

impl PortFrame {
    /// Origin in millimetres.
    pub fn origin_mm(&self) -> [f64; 3] {
        self.origin_nm.map(Nm::to_mm_f64)
    }

    /// Contact-side / ribbon-normal axis: `mating_axis × index_axis` (`+Y`
    /// when `index_axis` is `+X` and `mating_axis` is `+Z`).
    pub fn normal_axis(&self) -> [f64; 3] {
        cross(self.mating_axis, self.index_axis)
    }

    /// Whether both stored axes are finite.
    pub fn axes_finite(&self) -> bool {
        self.mating_axis.iter().all(|v| v.is_finite())
            && self.index_axis.iter().all(|v| v.is_finite())
    }

    /// Whether `mating_axis` and `index_axis` are unit vectors perpendicular
    /// within [`DIRECTION_TOLERANCE`], making `(index_axis, normal_axis,
    /// mating_axis)` a right-handed orthonormal frame.
    pub fn is_valid(&self) -> bool {
        unit(self.mating_axis)
            && unit(self.index_axis)
            && dot(self.mating_axis, self.index_axis).abs() <= DIRECTION_TOLERANCE
    }

    /// Whether `(index_axis, normal_axis, mating_axis)` forms a right-handed
    /// orthonormal basis (`det ≈ +1`).
    pub fn is_right_handed(&self) -> bool {
        if !self.is_valid() {
            return false;
        }
        let normal = self.normal_axis();
        unit(normal) && (dot(cross(self.index_axis, normal), self.mating_axis) - 1.0).abs() <= 1e-4
    }
}

/// Mechanical gender of a mating port.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PortGender {
    Male,
    Female,
    Hermaphroditic,
    Neutral,
}

/// Contact side inside an FFC/FPC slot or on an individual contact.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ContactSide {
    Top,
    Bottom,
    Dual,
}

/// Cable or plug entry orientation relative to the board surface.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum EntryOrientation {
    Horizontal,
    Vertical,
}

/// Allowed discrete clocking rotations about `mating_axis` when mated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Keying {
    /// Polarized: only 0° alignment is valid.
    Polarized,
    /// Symmetric: 0° or 180° alignment is valid.
    Symmetric180,
    /// Discrete list of valid clocking angles.
    Discrete(Vec<Angle>),
    /// Arbitrary rotation about `mating_axis` (standoffs, holes, coax).
    FreeRotation,
}

/// Extensible semantic interface taxonomy determining mating compatibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PortInterface {
    FfcFpc {
        pitch_nm: Nm,
        positions: u32,
        contact_side: ContactSide,
        cable_thickness_min_nm: Nm,
        cable_thickness_max_nm: Nm,
        entry: EntryOrientation,
    },
    PinHeader {
        pitch_nm: Nm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row_pitch_nm: Option<Nm>,
        rows: u32,
        columns: u32,
        gender: PortGender,
        shrouded: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        post_length_nm: Option<Nm>,
    },
    Mezzanine {
        family: String,
        pitch_nm: Nm,
        positions: u32,
        rows: u32,
        gender: PortGender,
        stack_height_contribution_nm: Nm,
    },
    WireToBoard {
        family: String,
        pitch_nm: Nm,
        positions: u32,
        gender: PortGender,
        entry: EntryOrientation,
    },
    PanelIo {
        standard: String,
        gender: PortGender,
    },
    ThreadedFastener {
        thread: String,
        gender: PortGender,
        outer_diameter_nm: Nm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standoff_height_nm: Option<Nm>,
    },
    ClearanceHole {
        diameter_nm: Nm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_clearance_diameter_nm: Option<Nm>,
        plated: bool,
    },
    AlignmentFeature {
        diameter_nm: Nm,
        gender: PortGender,
    },
    Custom {
        family: String,
        gender: PortGender,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        params: BTreeMap<String, String>,
    },
}

impl PortInterface {
    fn within_bounds(&self) -> bool {
        match self {
            Self::Mezzanine { family, .. } | Self::WireToBoard { family, .. } => {
                family.len() <= MAX_LABEL
            }
            Self::PanelIo { standard, .. } => standard.len() <= MAX_LABEL,
            Self::ThreadedFastener { thread, .. } => thread.len() <= MAX_LABEL,
            Self::Custom { family, params, .. } => {
                family.len() <= MAX_LABEL
                    && params.len() <= MAX_CUSTOM_PARAMS
                    && params
                        .iter()
                        .all(|(k, v)| k.len() <= MAX_LABEL && v.len() <= MAX_LABEL)
            }
            Self::FfcFpc { .. }
            | Self::PinHeader { .. }
            | Self::ClearanceHole { .. }
            | Self::AlignmentFeature { .. } => true,
        }
    }

    fn problem(&self) -> Option<String> {
        match self {
            Self::FfcFpc {
                pitch_nm,
                positions,
                cable_thickness_min_nm,
                cable_thickness_max_nm,
                ..
            } => {
                if *pitch_nm <= Nm::ZERO {
                    Some("FFC/FPC pitch must be positive".into())
                } else if *positions == 0 {
                    Some("FFC/FPC position count must be positive".into())
                } else if *cable_thickness_min_nm <= Nm::ZERO
                    || *cable_thickness_max_nm < *cable_thickness_min_nm
                {
                    Some("FFC/FPC cable thickness range must be positive and ordered".into())
                } else {
                    None
                }
            }
            Self::PinHeader {
                pitch_nm,
                row_pitch_nm,
                rows,
                columns,
                post_length_nm,
                ..
            } => {
                if *pitch_nm <= Nm::ZERO || *rows == 0 || *columns == 0 {
                    Some("pin header pitch, rows and columns must be positive".into())
                } else if row_pitch_nm.is_some_and(|p| p <= Nm::ZERO) {
                    Some("pin header row pitch must be positive".into())
                } else if post_length_nm.is_some_and(|l| l <= Nm::ZERO) {
                    Some("pin header post length must be positive".into())
                } else {
                    None
                }
            }
            Self::Mezzanine {
                family,
                pitch_nm,
                positions,
                rows,
                stack_height_contribution_nm,
                ..
            } => {
                if family.trim().is_empty() {
                    Some("mezzanine interface needs a family name".into())
                } else if *pitch_nm <= Nm::ZERO || *positions == 0 || *rows == 0 {
                    Some("mezzanine pitch, positions and rows must be positive".into())
                } else if *stack_height_contribution_nm < Nm::ZERO {
                    Some("mezzanine stack height contribution cannot be negative".into())
                } else {
                    None
                }
            }
            Self::WireToBoard {
                family,
                pitch_nm,
                positions,
                ..
            } => {
                if family.trim().is_empty() {
                    Some("wire-to-board interface needs a family name".into())
                } else if *pitch_nm <= Nm::ZERO || *positions == 0 {
                    Some("wire-to-board pitch and positions must be positive".into())
                } else {
                    None
                }
            }
            Self::PanelIo { standard, .. } => standard
                .trim()
                .is_empty()
                .then(|| "panel I/O interface needs a standard name".into()),
            Self::ThreadedFastener {
                thread,
                outer_diameter_nm,
                standoff_height_nm,
                ..
            } => {
                if thread.trim().is_empty() {
                    Some("threaded fastener needs a thread designation".into())
                } else if *outer_diameter_nm <= Nm::ZERO {
                    Some("threaded fastener outer diameter must be positive".into())
                } else if standoff_height_nm.is_some_and(|h| h <= Nm::ZERO) {
                    Some("standoff height must be positive".into())
                } else {
                    None
                }
            }
            Self::ClearanceHole {
                diameter_nm,
                head_clearance_diameter_nm,
                ..
            } => {
                if *diameter_nm <= Nm::ZERO {
                    Some("clearance hole diameter must be positive".into())
                } else if head_clearance_diameter_nm.is_some_and(|d| d <= Nm::ZERO) {
                    Some("head clearance diameter must be positive".into())
                } else {
                    None
                }
            }
            Self::AlignmentFeature { diameter_nm, .. } => (*diameter_nm <= Nm::ZERO)
                .then(|| "alignment feature diameter must be positive".into()),
            Self::Custom { family, .. } => family
                .trim()
                .is_empty()
                .then(|| "custom interface needs a family name".into()),
        }
    }
}

/// Exact 3D contact point of one electrical terminal inside a mating port (in
/// package model coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PortContact {
    /// 1-based physical contact position along the port.
    pub index: u32,
    /// Package terminal bound to this contact.
    pub terminal: PackageTerminalId,
    /// Exact 3D contact point inside the connector cavity or pin tip.
    pub position_nm: [Nm; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_side: Option<ContactSide>,
}

/// Keepout / engagement clearance envelope in port-local coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PortKeepout {
    /// Width (along `index_axis`) × height (along `normal_axis`).
    pub aperture_nm: [Nm; 2],
    #[serde(default)]
    pub corner_radius_nm: Nm,
    /// Insertion / plug / actuator clearance along `+mating_axis`.
    pub reach_nm: Nm,
}

impl PortKeepout {
    fn problem(&self) -> Option<String> {
        let smaller = self.aperture_nm[0].min(self.aperture_nm[1]);
        if self.aperture_nm[0] <= Nm::ZERO || self.aperture_nm[1] <= Nm::ZERO {
            Some("a keepout aperture needs positive width and height".into())
        } else if self.corner_radius_nm < Nm::ZERO
            || self.corner_radius_nm.get().saturating_mul(2) > smaller.get()
        {
            Some("a keepout corner radius lies between 0 and half the smaller aperture side".into())
        } else if self.reach_nm <= Nm::ZERO {
            Some("a keepout reach must be positive".into())
        } else {
            None
        }
    }
}

/// A first-class mating port declared on a package in its model frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MatingPort {
    /// Unique port name within the package (`[a-z][a-z0-9_]*`).
    pub name: String,
    pub frame: PortFrame,
    pub interface: PortInterface,
    pub keying: Keying,
    /// How far a cable or plug seats inside the port along `-mating_axis`.
    #[serde(default)]
    pub engagement_nm: Nm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepout: Option<PortKeepout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contacts: Vec<PortContact>,
    /// True for enclosure-facing I/O ports exported to linked mechanical designs.
    #[serde(default)]
    pub external: bool,
    #[serde(default)]
    pub origin: PortOrigin,
}

impl MatingPort {
    pub fn within_bounds(&self) -> bool {
        self.name.len() <= MAX_DATUM_NAME
            && self.contacts.len() <= MAX_PORT_CONTACTS
            && self.interface.within_bounds()
            && match &self.keying {
                Keying::Discrete(angles) => angles.len() <= MAX_KEYING_ANGLES,
                _ => true,
            }
    }

    pub fn geometry_finite(&self) -> bool {
        self.frame.axes_finite()
    }

    /// Every problem with this port on its own against the package's terminals.
    pub fn problems(&self, terminals: &[PackageTerminal]) -> Vec<String> {
        let mut out = Vec::new();
        let name_ok = DatumName(self.name.clone()).valid_for_package();
        if !name_ok {
            out.push(format!(
                "‘{}’ is not a valid mating port name (lower case [a-z][a-z0-9_]*, at most \
                 {MAX_DATUM_NAME} bytes, not frame or envelope)",
                self.name.chars().take(40).collect::<String>()
            ));
        }
        let label = if self.name.is_empty() {
            "unnamed port"
        } else {
            self.name.as_str()
        };
        if !self.frame.is_valid() {
            out.push(format!(
                "{label}: a port frame needs perpendicular unit mating and index axes"
            ));
        }
        if self.engagement_nm < Nm::ZERO {
            out.push(format!("{label}: engagement depth cannot be negative"));
        }
        if let Some(keepout) = &self.keepout
            && let Some(p) = keepout.problem()
        {
            out.push(format!("{label}: {p}"));
        }
        if let Some(p) = self.interface.problem() {
            out.push(format!("{label}: {p}"));
        }
        if let Keying::Discrete(angles) = &self.keying
            && angles.is_empty()
        {
            out.push(format!(
                "{label}: discrete keying needs at least one allowed angle"
            ));
        }
        if self.contacts.len() > MAX_PORT_CONTACTS {
            out.push(format!(
                "{label}: a port declares at most {MAX_PORT_CONTACTS} contacts"
            ));
        }
        let mut indices = BTreeSet::new();
        for contact in &self.contacts {
            if contact.index == 0 || !indices.insert(contact.index) {
                out.push(format!(
                    "{label}: contact index {} must be positive and unique",
                    contact.index
                ));
            }
            if !terminals.iter().any(|t| t.id == contact.terminal) {
                out.push(format!(
                    "{label}: contact {} names a terminal the package does not have",
                    contact.index
                ));
            }
        }
        out
    }
}

/// Problems with a package's mating ports: each port's own rules, the total
/// count, and repeated names.
pub fn port_problems(ports: &[MatingPort], terminals: &[PackageTerminal]) -> Vec<String> {
    let mut out = Vec::new();
    for port in ports {
        out.extend(port.problems(terminals));
    }
    if ports.len() > MAX_PACKAGE_PORTS {
        out.push(format!(
            "a package declares at most {MAX_PACKAGE_PORTS} mating ports"
        ));
    }
    let mut names = BTreeSet::new();
    for port in ports {
        if !names.insert(port.name.as_str()) {
            out.push(format!("two mating ports are named {}", port.name));
        }
    }
    out
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit(v: [f64; 3]) -> bool {
    v.iter().all(|c| c.is_finite()) && (dot(v, v).sqrt() - 1.0).abs() <= DIRECTION_TOLERANCE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Error, Result};
    use crate::tests::support::nm;

    fn sample_terminals() -> Vec<PackageTerminal> {
        vec![
            PackageTerminal {
                id: PackageTerminalId(1),
                designation: "1".into(),
            },
            PackageTerminal {
                id: PackageTerminalId(2),
                designation: "2".into(),
            },
        ]
    }

    fn sample_ffc_port() -> MatingPort {
        MatingPort {
            name: "ffc_slot".into(),
            frame: PortFrame {
                origin_nm: [nm(0.0), nm(-2.0), nm(1.1)],
                mating_axis: [0.0, -1.0, 0.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::FfcFpc {
                pitch_nm: nm(0.5),
                positions: 2,
                contact_side: ContactSide::Bottom,
                cable_thickness_min_nm: nm(0.27),
                cable_thickness_max_nm: nm(0.33),
                entry: EntryOrientation::Horizontal,
            },
            keying: Keying::Polarized,
            engagement_nm: nm(2.2),
            keepout: Some(PortKeepout {
                aperture_nm: [nm(4.0), nm(1.8)],
                corner_radius_nm: nm(0.1),
                reach_nm: nm(5.0),
            }),
            contacts: vec![
                PortContact {
                    index: 1,
                    terminal: PackageTerminalId(1),
                    position_nm: [nm(-0.25), nm(-1.0), nm(1.1)],
                    contact_side: Some(ContactSide::Bottom),
                },
                PortContact {
                    index: 2,
                    terminal: PackageTerminalId(2),
                    position_nm: [nm(0.25), nm(-1.0), nm(1.1)],
                    contact_side: Some(ContactSide::Bottom),
                },
            ],
            external: false,
            origin: PortOrigin::Generator,
        }
    }

    #[test]
    fn port_frame_right_handed_and_orthogonality() {
        let valid = PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        };
        assert!(valid.is_valid());
        assert!(valid.is_right_handed());
        assert_eq!(valid.normal_axis(), [0.0, 1.0, 0.0]);

        let horizontal = PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, -1.0, 0.0],
            index_axis: [1.0, 0.0, 0.0],
        };
        assert!(horizontal.is_valid());
        assert!(horizontal.is_right_handed());
        assert_eq!(horizontal.normal_axis(), [0.0, 0.0, 1.0]);

        let skew = PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [1.0, 0.0, 0.0],
            index_axis: [1.0, 1.0, 0.0],
        };
        assert!(!skew.is_valid());
        assert!(!skew.is_right_handed());

        let parallel = PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [0.0, 0.0, -1.0],
        };
        assert!(!parallel.is_valid());
    }

    #[test]
    fn mating_port_serde_round_trip_and_validation() -> Result<()> {
        let port = sample_ffc_port();
        let terminals = sample_terminals();
        assert_eq!(
            port_problems(std::slice::from_ref(&port), &terminals),
            Vec::<String>::new()
        );

        let json = serde_json::to_string(&port).map_err(|e| Error::Invalid(e.to_string()))?;
        let back: MatingPort =
            serde_json::from_str(&json).map_err(|e| Error::Invalid(e.to_string()))?;
        assert_eq!(back, port);
        Ok(())
    }

    #[test]
    fn port_problems_catches_invalid_names_duplicates_bad_contacts_and_negatives() {
        let terminals = sample_terminals();
        let mut bad = sample_ffc_port();
        bad.name = "frame".into();
        bad.engagement_nm = nm(-1.0);
        bad.contacts[1].terminal = PackageTerminalId(99);
        let problems = port_problems(&[bad], &terminals);
        assert!(
            problems
                .iter()
                .any(|p| p.contains("not a valid mating port name"))
        );
        assert!(problems.iter().any(|p| p.contains("engagement depth")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("terminal the package does not have"))
        );

        let dup = sample_ffc_port();
        let dup_problems = port_problems(&[dup.clone(), dup], &terminals);
        assert!(
            dup_problems
                .iter()
                .any(|p| p.contains("two mating ports are named ffc_slot"))
        );
    }
}
