//! Ergonomic `no_std`, integer-exact mating port builders and validation for
//! generator modules.
//!
//! Every direction vector uses parts-per-million (`1_000_000 = 1.0`,
//! [`v1::AXIS_PPM_UNIT`]) so deterministic WASM generator modules never emit
//! floating-point instructions.
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_abi::v1::{
    AXIS_PPM_UNIT, ContactSide, EntryOrientation, Keying, MatingPort, Point3, PortContact,
    PortFrame, PortGender, PortInterface, PortKeepout, Problem, Terminal, limits,
};

/// `+X` unit vector in parts per million (`[1_000_000, 0, 0]`).
pub const POS_X: [i32; 3] = [AXIS_PPM_UNIT, 0, 0];
/// `-X` unit vector in parts per million (`[-1_000_000, 0, 0]`).
pub const NEG_X: [i32; 3] = [-AXIS_PPM_UNIT, 0, 0];
/// `+Y` unit vector in parts per million (`[0, 1_000_000, 0]`).
pub const POS_Y: [i32; 3] = [0, AXIS_PPM_UNIT, 0];
/// `-Y` unit vector in parts per million (`[0, -1_000_000, 0]`).
pub const NEG_Y: [i32; 3] = [0, -AXIS_PPM_UNIT, 0];
/// `+Z` unit vector in parts per million (`[0, 0, 1_000_000]`).
pub const POS_Z: [i32; 3] = [0, 0, AXIS_PPM_UNIT];
/// `-Z` unit vector in parts per million (`[0, 0, -1_000_000]`).
pub const NEG_Z: [i32; 3] = [0, 0, -AXIS_PPM_UNIT];

/// Maximum port name length in bytes (matches core `MAX_DATUM_NAME`).
pub const MAX_PORT_NAME: usize = 32;

/// Squared unit length in ppm² (`10^12`).
const UNIT_LEN_SQ: i128 = (AXIS_PPM_UNIT as i128) * (AXIS_PPM_UNIT as i128);
/// Tolerance on squared unit length (~10 ppm on length).
const UNIT_LEN_SQ_TOL: i128 = 20_000_000;
/// Tolerance on dot product of orthogonal unit vectors in ppm² (`|cos θ| ≤ 1e-5`).
const ORTHO_DOT_TOL: i128 = 10_000_000;

/// Construct a [`PortFrame`] from origin (nm) and ppm unit axes.
pub const fn frame(
    origin_nm: Point3,
    mating_axis_ppm: [i32; 3],
    index_axis_ppm: [i32; 3],
) -> PortFrame {
    PortFrame {
        origin_nm,
        mating_axis_ppm,
        index_axis_ppm,
    }
}

/// Construct a [`PortKeepout`] in nanometres.
pub const fn keepout(aperture_nm: [i64; 2], corner_radius_nm: i64, reach_nm: i64) -> PortKeepout {
    PortKeepout {
        aperture_nm,
        corner_radius_nm,
        reach_nm,
    }
}

/// Construct a [`PortContact`] without an explicit per-contact side.
pub fn contact(index: u32, terminal: impl Into<String>, position_nm: Point3) -> PortContact {
    PortContact {
        index,
        terminal: terminal.into(),
        position_nm,
        contact_side: None,
    }
}

/// Construct a [`PortContact`] with an explicit per-contact side.
pub fn contact_on_side(
    index: u32,
    terminal: impl Into<String>,
    position_nm: Point3,
    contact_side: ContactSide,
) -> PortContact {
    PortContact {
        index,
        terminal: terminal.into(),
        position_nm,
        contact_side: Some(contact_side),
    }
}

/// Inputs for constructing an FFC/FPC ZIF receptacle port via [`ffc_zif`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfcZifSpec {
    pub name: String,
    pub frame: PortFrame,
    pub pitch_nm: i64,
    pub positions: u32,
    pub contact_side: ContactSide,
    pub cable_thickness_min_nm: i64,
    pub cable_thickness_max_nm: i64,
    pub entry: EntryOrientation,
    pub engagement_nm: i64,
    pub keepout: Option<PortKeepout>,
    pub contacts: Vec<PortContact>,
}

/// Build an FFC/FPC ZIF receptacle [`MatingPort`] (polarized, internal).
pub fn ffc_zif(spec: FfcZifSpec) -> MatingPort {
    MatingPort {
        name: spec.name,
        frame: spec.frame,
        interface: PortInterface::FfcFpc {
            pitch_nm: spec.pitch_nm,
            positions: spec.positions,
            contact_side: spec.contact_side,
            cable_thickness_min_nm: spec.cable_thickness_min_nm,
            cable_thickness_max_nm: spec.cable_thickness_max_nm,
            entry: spec.entry,
        },
        keying: Keying::Polarized,
        engagement_nm: spec.engagement_nm,
        keepout: spec.keepout,
        contacts: spec.contacts,
        external: false,
    }
}

/// Inputs for constructing a pin header or socket port via [`pin_header`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinHeaderSpec {
    pub name: String,
    pub frame: PortFrame,
    pub pitch_nm: i64,
    pub row_pitch_nm: Option<i64>,
    pub rows: u32,
    pub columns: u32,
    pub gender: PortGender,
    pub shrouded: bool,
    pub post_length_nm: Option<i64>,
    pub keying: Keying,
    pub engagement_nm: i64,
    pub keepout: Option<PortKeepout>,
    pub contacts: Vec<PortContact>,
}

/// Build a pin header or socket [`MatingPort`].
pub fn pin_header(spec: PinHeaderSpec) -> MatingPort {
    MatingPort {
        name: spec.name,
        frame: spec.frame,
        interface: PortInterface::PinHeader {
            pitch_nm: spec.pitch_nm,
            row_pitch_nm: spec.row_pitch_nm,
            rows: spec.rows,
            columns: spec.columns,
            gender: spec.gender,
            shrouded: spec.shrouded,
            post_length_nm: spec.post_length_nm,
        },
        keying: spec.keying,
        engagement_nm: spec.engagement_nm,
        keepout: spec.keepout,
        contacts: spec.contacts,
        external: false,
    }
}

/// Inputs for constructing a mezzanine board-to-board port via [`mezzanine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MezzanineSpec {
    pub name: String,
    pub frame: PortFrame,
    pub family: String,
    pub pitch_nm: i64,
    pub positions: u32,
    pub rows: u32,
    pub gender: PortGender,
    pub stack_height_contribution_nm: i64,
    pub keying: Keying,
    pub engagement_nm: i64,
    pub keepout: Option<PortKeepout>,
    pub contacts: Vec<PortContact>,
}

/// Build a mezzanine board-to-board [`MatingPort`].
pub fn mezzanine(spec: MezzanineSpec) -> MatingPort {
    MatingPort {
        name: spec.name,
        frame: spec.frame,
        interface: PortInterface::Mezzanine {
            family: spec.family,
            pitch_nm: spec.pitch_nm,
            positions: spec.positions,
            rows: spec.rows,
            gender: spec.gender,
            stack_height_contribution_nm: spec.stack_height_contribution_nm,
        },
        keying: spec.keying,
        engagement_nm: spec.engagement_nm,
        keepout: spec.keepout,
        contacts: spec.contacts,
        external: false,
    }
}

/// Inputs for constructing a wire-to-board connector port via [`wire_to_board`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireToBoardSpec {
    pub name: String,
    pub frame: PortFrame,
    pub family: String,
    pub pitch_nm: i64,
    pub positions: u32,
    pub gender: PortGender,
    pub entry: EntryOrientation,
    pub keying: Keying,
    pub engagement_nm: i64,
    pub keepout: Option<PortKeepout>,
    pub contacts: Vec<PortContact>,
}

/// Build a wire-to-board [`MatingPort`].
pub fn wire_to_board(spec: WireToBoardSpec) -> MatingPort {
    MatingPort {
        name: spec.name,
        frame: spec.frame,
        interface: PortInterface::WireToBoard {
            family: spec.family,
            pitch_nm: spec.pitch_nm,
            positions: spec.positions,
            gender: spec.gender,
            entry: spec.entry,
        },
        keying: spec.keying,
        engagement_nm: spec.engagement_nm,
        keepout: spec.keepout,
        contacts: spec.contacts,
        external: false,
    }
}

/// Inputs for constructing a standoff's bottom and top mounting ports via
/// [`standoff_pair`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandoffPairSpec {
    pub thread: String,
    pub outer_diameter_nm: i64,
    pub length_nm: i64,
    pub top_gender: PortGender,
    pub bottom_gender: PortGender,
}

/// Build the canonical `bottom_mount` (`z = 0`, `-Z`) and `top_mount`
/// (`z = length_nm`, `+Z`) mechanical [`MatingPort`] pair for a standoff.
pub fn standoff_pair(spec: StandoffPairSpec) -> Vec<MatingPort> {
    let bottom = MatingPort {
        name: String::from("bottom_mount"),
        frame: frame([0, 0, 0], NEG_Z, POS_X),
        interface: PortInterface::ThreadedFastener {
            thread: spec.thread.clone(),
            gender: spec.bottom_gender,
            outer_diameter_nm: spec.outer_diameter_nm,
            standoff_height_nm: Some(spec.length_nm),
        },
        keying: Keying::FreeRotation,
        engagement_nm: 0,
        keepout: None,
        contacts: Vec::new(),
        external: false,
    };
    let top = MatingPort {
        name: String::from("top_mount"),
        frame: frame([0, 0, spec.length_nm], POS_Z, POS_X),
        interface: PortInterface::ThreadedFastener {
            thread: spec.thread,
            gender: spec.top_gender,
            outer_diameter_nm: spec.outer_diameter_nm,
            standoff_height_nm: Some(spec.length_nm),
        },
        keying: Keying::FreeRotation,
        engagement_nm: 0,
        keepout: None,
        contacts: Vec::new(),
        external: false,
    };
    vec![bottom, top]
}

/// Inputs for constructing an enclosure-facing panel I/O port via [`panel_io`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelIoSpec {
    pub name: String,
    pub frame: PortFrame,
    pub standard: String,
    pub gender: PortGender,
    pub keying: Keying,
    pub engagement_nm: i64,
    pub keepout: Option<PortKeepout>,
    pub contacts: Vec<PortContact>,
}

/// Build an external panel I/O [`MatingPort`] (`external: true`).
pub fn panel_io(spec: PanelIoSpec) -> MatingPort {
    MatingPort {
        name: spec.name,
        frame: spec.frame,
        interface: PortInterface::PanelIo {
            standard: spec.standard,
            gender: spec.gender,
        },
        keying: spec.keying,
        engagement_nm: spec.engagement_nm,
        keepout: spec.keepout,
        contacts: spec.contacts,
        external: true,
    }
}

/// Validate a generator's mating ports against its component terminals.
///
/// Checks port count, unique valid port names, integer unit-orthogonal frames,
/// non-negative engagement, positive interface/keepout dimensions, unique
/// 1-based contact indices, and that every [`PortContact::terminal`] names an
/// electrical terminal in `terminals` (present and `unconnected.is_none()`).
pub fn validate_ports(ports: &[MatingPort], terminals: &[Terminal]) -> Result<(), Vec<Problem>> {
    let mut problems = Vec::new();
    let mut push = |code: &str, field: Option<String>, message: String| {
        problems.push(Problem {
            code: String::from(code),
            field,
            message,
        });
    };

    if ports.len() > limits::PORTS {
        push(
            "port.count",
            None,
            format!(
                "A package may declare at most {} mating ports.",
                limits::PORTS
            ),
        );
    }

    let electrical: BTreeSet<&str> = terminals
        .iter()
        .filter(|t| t.unconnected.is_none())
        .map(|t| t.key.as_str())
        .collect();
    let mut names = BTreeSet::new();

    for port in ports {
        if !valid_port_name(&port.name) {
            push(
                "port.name",
                Some(port.name.clone()),
                format!(
                    "Port name '{}' must match [a-z][a-z0-9_]*, be at most {} bytes, and not be 'frame' or 'envelope'.",
                    port.name, MAX_PORT_NAME
                ),
            );
        } else if !names.insert(port.name.as_str()) {
            push(
                "port.duplicate",
                Some(port.name.clone()),
                format!("Duplicate mating port name '{}'.", port.name),
            );
        }

        if !frame_valid(&port.frame) {
            push(
                "port.frame",
                Some(port.name.clone()),
                format!(
                    "Port '{}' must have unit-length orthogonal mating and index axes.",
                    port.name
                ),
            );
        }

        if port.engagement_nm < 0 {
            push(
                "port.engagement",
                Some(port.name.clone()),
                format!("Port '{}' cannot have negative engagement.", port.name),
            );
        }

        if let Some(keepout) = port.keepout {
            let smaller = keepout.aperture_nm[0].min(keepout.aperture_nm[1]);
            if keepout.aperture_nm[0] <= 0 || keepout.aperture_nm[1] <= 0 {
                push(
                    "port.keepout",
                    Some(port.name.clone()),
                    format!("Port '{}' keepout aperture must be positive.", port.name),
                );
            } else if keepout.corner_radius_nm < 0
                || keepout.corner_radius_nm.saturating_mul(2) > smaller
            {
                push(
                    "port.keepout",
                    Some(port.name.clone()),
                    format!(
                        "Port '{}' keepout corner radius must lie between 0 and half the smaller aperture side.",
                        port.name
                    ),
                );
            }
            if keepout.reach_nm <= 0 {
                push(
                    "port.keepout",
                    Some(port.name.clone()),
                    format!("Port '{}' keepout reach must be positive.", port.name),
                );
            }
        }

        if let Keying::Discrete(angles) = &port.keying
            && angles.is_empty()
        {
            push(
                "port.keying",
                Some(port.name.clone()),
                format!(
                    "Port '{}' discrete keying must list at least one angle.",
                    port.name
                ),
            );
        }

        validate_interface(&port.name, &port.interface, &mut push);

        let mut indices = BTreeSet::new();
        for contact in &port.contacts {
            if contact.index == 0 || !indices.insert(contact.index) {
                push(
                    "port.contact_index",
                    Some(port.name.clone()),
                    format!(
                        "Port '{}' contact index {} must be positive and unique.",
                        port.name, contact.index
                    ),
                );
            }
            if !electrical.contains(contact.terminal.as_str()) {
                push(
                    "port.contact_terminal",
                    Some(port.name.clone()),
                    format!(
                        "Port '{}' contact {} references terminal '{}', which is not an electrical terminal.",
                        port.name, contact.index, contact.terminal
                    ),
                );
            }
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn validate_interface(
    port_name: &str,
    interface: &PortInterface,
    push: &mut impl FnMut(&str, Option<String>, String),
) {
    match interface {
        PortInterface::FfcFpc {
            pitch_nm,
            positions,
            cable_thickness_min_nm,
            cable_thickness_max_nm,
            ..
        } => {
            if *pitch_nm <= 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' FFC/FPC pitch must be positive."),
                );
            }
            if *positions == 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' FFC/FPC positions must be positive."),
                );
            }
            if *cable_thickness_min_nm <= 0 || *cable_thickness_max_nm < *cable_thickness_min_nm {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' FFC/FPC cable thickness range must be positive and ordered."
                    ),
                );
            }
        }
        PortInterface::PinHeader {
            pitch_nm,
            row_pitch_nm,
            rows,
            columns,
            post_length_nm,
            ..
        } => {
            if *pitch_nm <= 0 || *rows == 0 || *columns == 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' pin header pitch, rows and columns must be positive."
                    ),
                );
            }
            if row_pitch_nm.is_some_and(|p| p <= 0) {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' pin header row pitch must be positive."),
                );
            }
            if post_length_nm.is_some_and(|l| l <= 0) {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' pin header post length must be positive."),
                );
            }
        }
        PortInterface::Mezzanine {
            family,
            pitch_nm,
            positions,
            rows,
            stack_height_contribution_nm,
            ..
        } => {
            if family.trim().is_empty() || *pitch_nm <= 0 || *positions == 0 || *rows == 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' mezzanine family must be non-empty and pitch, positions and rows positive."
                    ),
                );
            }
            if *stack_height_contribution_nm < 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' mezzanine stack height contribution cannot be negative."
                    ),
                );
            }
        }
        PortInterface::WireToBoard {
            family,
            pitch_nm,
            positions,
            ..
        } => {
            if family.trim().is_empty() || *pitch_nm <= 0 || *positions == 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' wire-to-board family must be non-empty and pitch and positions positive."
                    ),
                );
            }
        }
        PortInterface::PanelIo { standard, .. } => {
            if standard.trim().is_empty() {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' panel I/O standard must be non-empty."),
                );
            }
        }
        PortInterface::ThreadedFastener {
            thread,
            outer_diameter_nm,
            standoff_height_nm,
            ..
        } => {
            if thread.trim().is_empty() || *outer_diameter_nm <= 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' threaded fastener needs a thread designation and positive outer diameter."
                    ),
                );
            }
            if standoff_height_nm.is_some_and(|h| h <= 0) {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' standoff height must be positive when provided."),
                );
            }
        }
        PortInterface::ClearanceHole {
            diameter_nm,
            head_clearance_diameter_nm,
            ..
        } => {
            if *diameter_nm <= 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' clearance hole diameter must be positive."),
                );
            }
            if head_clearance_diameter_nm.is_some_and(|d| d <= 0) {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!(
                        "Port '{port_name}' clearance hole head diameter must be positive when provided."
                    ),
                );
            }
        }
        PortInterface::AlignmentFeature { diameter_nm, .. } => {
            if *diameter_nm <= 0 {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' alignment feature diameter must be positive."),
                );
            }
        }
        PortInterface::Custom { family, .. } => {
            if family.trim().is_empty() {
                push(
                    "port.interface",
                    Some(String::from(port_name)),
                    format!("Port '{port_name}' custom interface family must be non-empty."),
                );
            }
        }
    }
}

fn valid_port_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= MAX_PORT_NAME
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && name != "frame"
        && name != "envelope"
}

fn dot_ppm(a: [i32; 3], b: [i32; 3]) -> i128 {
    i128::from(a[0]) * i128::from(b[0])
        + i128::from(a[1]) * i128::from(b[1])
        + i128::from(a[2]) * i128::from(b[2])
}

fn frame_valid(frame: &PortFrame) -> bool {
    let m_sq = dot_ppm(frame.mating_axis_ppm, frame.mating_axis_ppm);
    let i_sq = dot_ppm(frame.index_axis_ppm, frame.index_axis_ppm);
    let dot = dot_ppm(frame.mating_axis_ppm, frame.index_axis_ppm);
    (m_sq - UNIT_LEN_SQ).abs() <= UNIT_LEN_SQ_TOL
        && (i_sq - UNIT_LEN_SQ).abs() <= UNIT_LEN_SQ_TOL
        && dot.abs() <= ORTHO_DOT_TOL
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_generator_abi::v1::{Direction, Unconnected};

    fn electrical_terminal(key: &str) -> Terminal {
        Terminal {
            key: String::from(key),
            name: String::from(key),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        }
    }

    #[test]
    fn ffc_zif_constructor_and_validation_pass() {
        let terminals = vec![electrical_terminal("1"), electrical_terminal("2")];
        let port = ffc_zif(FfcZifSpec {
            name: String::from("ffc_slot"),
            frame: frame([0, -2_000_000, 1_100_000], NEG_Y, POS_X),
            pitch_nm: 500_000,
            positions: 2,
            contact_side: ContactSide::Bottom,
            cable_thickness_min_nm: 270_000,
            cable_thickness_max_nm: 330_000,
            entry: EntryOrientation::Horizontal,
            engagement_nm: 2_200_000,
            keepout: Some(keepout([4_000_000, 1_800_000], 100_000, 5_000_000)),
            contacts: vec![
                contact_on_side(
                    1,
                    "1",
                    [-250_000, -1_000_000, 1_100_000],
                    ContactSide::Bottom,
                ),
                contact_on_side(
                    2,
                    "2",
                    [250_000, -1_000_000, 1_100_000],
                    ContactSide::Bottom,
                ),
            ],
        });
        assert_eq!(validate_ports(&[port], &terminals), Ok(()));
    }

    #[test]
    fn validate_ports_rejects_missing_or_nc_terminal() {
        let mut nc = electrical_terminal("NC");
        nc.unconnected = Some(Unconnected::NotConnected);
        let terminals = vec![electrical_terminal("1"), nc];

        let port = wire_to_board(WireToBoardSpec {
            name: String::from("mating"),
            frame: frame([0, -1_000_000, 1_500_000], NEG_Y, POS_X),
            family: String::from("jst-sh"),
            pitch_nm: 1_000_000,
            positions: 2,
            gender: PortGender::Male,
            entry: EntryOrientation::Horizontal,
            keying: Keying::Polarized,
            engagement_nm: 1_500_000,
            keepout: None,
            contacts: vec![
                contact(1, "1", [-500_000, -500_000, 1_500_000]),
                contact(2, "MP", [500_000, -500_000, 1_500_000]),
                contact(3, "NC", [1_500_000, -500_000, 1_500_000]),
            ],
        });
        let errs = validate_ports(&[port], &terminals)
            .err()
            .unwrap_or_default();
        assert_eq!(errs.len(), 2);
        assert!(errs.iter().all(|p| p.code == "port.contact_terminal"));
    }

    #[test]
    fn standoff_pair_builds_bottom_and_top_mounts() {
        let ports = standoff_pair(StandoffPairSpec {
            thread: String::from("M3"),
            outer_diameter_nm: 3_000_000,
            length_nm: 15_000_000,
            top_gender: PortGender::Female,
            bottom_gender: PortGender::Female,
        });
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].name, "bottom_mount");
        assert_eq!(ports[0].frame.origin_nm, [0, 0, 0]);
        assert_eq!(ports[0].frame.mating_axis_ppm, NEG_Z);
        assert_eq!(ports[1].name, "top_mount");
        assert_eq!(ports[1].frame.origin_nm, [0, 0, 15_000_000]);
        assert_eq!(ports[1].frame.mating_axis_ppm, POS_Z);
        assert_eq!(validate_ports(&ports, &[]), Ok(()));
    }

    #[test]
    fn panel_io_sets_external_true() {
        let port = panel_io(PanelIoSpec {
            name: String::from("usb_c"),
            frame: frame([0, -4_500_000, 1_600_000], NEG_Y, POS_X),
            standard: String::from("usb-c"),
            gender: PortGender::Female,
            keying: Keying::Symmetric180,
            engagement_nm: 6_500_000,
            keepout: Some(keepout([8_940_000, 3_160_000], 1_250_000, 8_000_000)),
            contacts: Vec::new(),
        });
        assert!(port.external);
        assert_eq!(validate_ports(&[port], &[]), Ok(()));
    }

    #[test]
    fn validate_ports_rejects_non_orthogonal_axes() {
        let port = pin_header(PinHeaderSpec {
            name: String::from("mating"),
            frame: frame([0, 0, 2_500_000], POS_Z, POS_Z),
            pitch_nm: 2_540_000,
            row_pitch_nm: None,
            rows: 1,
            columns: 4,
            gender: PortGender::Male,
            shrouded: false,
            post_length_nm: Some(6_000_000),
            keying: Keying::Symmetric180,
            engagement_nm: 0,
            keepout: None,
            contacts: Vec::new(),
        });
        let errs = validate_ports(&[port], &[]).err().unwrap_or_default();
        assert!(errs.iter().any(|p| p.code == "port.frame"));
    }
}
