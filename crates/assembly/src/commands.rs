//! Shared, validated assembly mutation commands ([`AssemblyCommand`]) and
//! shorthand [`PortRef`] parsing used across Desktop (`assembly_ui`),
//! Automation/MCP (`assembly_multi`), and CLI (`sparksmith-cli assembly`).
//!
//! Pure and wasm-compatible: operates on [`AssemblySpec`] and loaded
//! [`sparksmith_core::model::Project`]s without filesystem or UI dependencies.
use crate::compat::{CompatibilityMode, CompatibilityReport, check_placed_port_compatibility};
use crate::mates::ResolvedAssembly;
use crate::model::{
    AssemblyConnection, AssemblyMate, AssemblySpec, BoardEntry, BoardSubstrate, ConductorKind,
    FfcCableType, HarnessWire, MateKind, NetBridge, NetBridgePurpose, PinMapMode, PortRef,
    TransformSpec,
};
use crate::solver::AssemblySolver;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::interface::package::PlacedPort;
use sparksmith_core::model::board::BoardFeatureId;
use sparksmith_core::model::{Layer, Project};
use sparksmith_core::units::{Angle, Nm};
use std::collections::BTreeMap;

/// Default FFC ribbon thickness (0.30 mm in nanometres).
pub const DEFAULT_FFC_THICKNESS_NM: i64 = 300_000;
/// Default FFC minimum bend radius (2.0 mm in nanometres).
pub const DEFAULT_FFC_MIN_BEND_RADIUS_NM: i64 = 2_000_000;
/// Default FFC service-loop slack (8.0 mm in nanometres).
pub const DEFAULT_FFC_SLACK_NM: i64 = 8_000_000;
/// Default wire-harness extra termination length (10.0 mm in nanometres).
pub const DEFAULT_HARNESS_EXTRA_TERM_NM: i64 = 10_000_000;

fn default_true() -> bool {
    true
}

/// Parse a shorthand [`PortRef`] label:
/// - `board:designator:port` -> [`PortRef::Component`]
/// - `board:hole_<id>:top|bottom` -> [`PortRef::BoardHole`]
/// - `mech:<mechanical>:<port>` -> [`PortRef::Mechanical`]
pub fn parse_port_ref(raw: &str) -> Result<PortRef, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    let [a, b, c] = parts.as_slice() else {
        return Err(format!(
            "invalid port ref '{raw}': expected 'board:designator:port', 'board:hole_<id>:top|bottom', or 'mech:<id>:<port>'"
        ));
    };
    if *a == "mech" {
        if b.is_empty() || c.is_empty() {
            return Err(format!("invalid mechanical port ref '{raw}'"));
        }
        return Ok(PortRef::mechanical(*b, *c));
    }
    if let Some(id_str) = b.strip_prefix("hole_") {
        let id: u32 = id_str
            .parse()
            .map_err(|_| format!("invalid board hole id in '{raw}'"))?;
        let face = match c.to_ascii_lowercase().as_str() {
            "top" => Layer::Top,
            "bottom" => Layer::Bottom,
            _ => {
                return Err(format!(
                    "invalid board hole face '{c}' in '{raw}': expected 'top' or 'bottom'"
                ));
            }
        };
        return Ok(PortRef::board_hole(*a, BoardFeatureId(id), face));
    }
    if a.is_empty() || b.is_empty() || c.is_empty() {
        return Err(format!("invalid component port ref '{raw}'"));
    }
    Ok(PortRef::component(*a, *b, *c))
}

/// Return every [`CompatibilityMode`] label (`mechanical_mate`, `direct_mate`,
/// `flex_interconnect`, `cable_harness`) under which two placed ports are compatible.
pub fn compatible_modes_for_pair(a: &PlacedPort, b: &PlacedPort) -> Vec<&'static str> {
    let modes = [
        (
            "mechanical_mate",
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: Angle::ZERO,
            },
        ),
        (
            "direct_mate",
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        ),
        (
            "flex_interconnect",
            CompatibilityMode::FlexInterconnect {
                cable_thickness_nm: None,
            },
        ),
        ("cable_harness", CompatibilityMode::CableHarness),
    ];
    modes
        .into_iter()
        .filter_map(|(label, mode)| {
            check_placed_port_compatibility(a, b, mode)
                .compatible
                .then_some(label)
        })
        .collect()
}

/// Parameters for building a validated [`AssemblyConnection`] between two ports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionBuildSpec {
    DirectMate {
        #[serde(default)]
        pin_map: PinMapMode,
        #[serde(default)]
        isolated: bool,
    },
    FlexInterconnect {
        cable_type: FfcCableType,
        thickness_nm: Nm,
        min_bend_radius_nm: Nm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nominal_length_nm: Option<Nm>,
        slack_nm: Nm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part_number: Option<String>,
        #[serde(default = "default_true")]
        expect_pin1_to_pin1: bool,
        #[serde(default)]
        isolated: bool,
    },
    CableHarness {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sleeve: Option<String>,
        /// Explicit wires; when empty, 1:1 discrete wires are generated from port contact counts.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        wires: Vec<HarnessWire>,
        extra_termination_length_nm: Nm,
        default_awg: u8,
        #[serde(default)]
        isolated: bool,
    },
}

/// Authoritative, validated mutation commands for [`AssemblySpec`].
///
/// Shared by Desktop (`assembly_ui`), Automation/MCP (`assembly_multi`), and CLI
/// (`sparksmith-cli assembly`) so all three surfaces enforce identical validation,
/// ID allocation, compatibility checking, and dangling-reference pruning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum AssemblyCommand {
    /// Append a new board entry to the assembly (rejecting duplicate IDs).
    AddBoard { entry: BoardEntry },
    /// Remove a board by ID and prune all mates, connections, and net bridges
    /// that reference it.
    RemoveBoard { board_id: String },
    /// Update a board's `grounded` flag and explicit `initial_pose` (move/rotate).
    SetBoardPose {
        board_id: String,
        grounded: bool,
        pose: TransformSpec,
    },
    /// Update optional metadata fields on an existing board entry.
    UpdateBoard {
        board_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thickness_override_nm: Option<Option<Nm>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        substrate: Option<BoardSubstrate>,
    },
    /// Detach all mates touching `board_id` and ground it at `pose`.
    DetachBoardMates {
        board_id: String,
        pose: TransformSpec,
    },
    /// Add or update a mechanical [`AssemblyMate`] between two ports.
    AddOrUpdateMate {
        /// Explicit mate ID; auto-allocated via `next_mate_id("mate_")` when `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// When `true`, an existing mate with the same `id` is replaced; when `false`, refused.
        #[serde(default)]
        replace_existing: bool,
        port_a: PortRef,
        port_b: PortRef,
        kind: MateKind,
        #[serde(default)]
        clocking_mdeg: Angle,
        #[serde(default)]
        offset_nm: Nm,
        #[serde(default)]
        suppressed: bool,
        /// Optional `(body_id, is_mechanical)` bodies to mark `grounded = false`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unground_bodies: Vec<(String, bool)>,
        /// When `true`, resolve both ports and enforce [`CompatibilityMode::MechanicalMate`].
        #[serde(default)]
        check_compatibility: bool,
    },
    /// Remove a mechanical mate by ID (refuses if not found).
    RemoveMate { id: String },
    /// Build and add or replace a validated connection between two ports.
    ConnectPorts {
        /// Explicit connection ID; auto-allocated when `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        replace_existing: bool,
        port_a: PortRef,
        port_b: PortRef,
        spec: ConnectionBuildSpec,
    },
    /// Insert or update a pre-built [`AssemblyConnection`].
    UpsertConnection {
        /// Original ID being edited (replaces in place if found); `None` inserts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editing_id: Option<String>,
        /// When `false` and `editing_id` is `None`, refuse if `connection.id()` already exists.
        #[serde(default)]
        replace_existing: bool,
        connection: AssemblyConnection,
    },
    /// Remove a connection by ID (refuses if not found).
    RemoveConnection { id: String },
    /// Add or replace a cross-board [`NetBridge`].
    AddOrUpdateNetBridge {
        /// Explicit bridge ID; auto-allocated via `next_bridge_id("bridge_")` when `None` or blank.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        replace_existing: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_id: Option<String>,
        board_a: String,
        net_a: String,
        board_b: String,
        net_b: String,
        purpose: NetBridgePurpose,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Update the [`NetBridgePurpose`] of an existing [`NetBridge`].
    SetNetBridgePurpose {
        id: String,
        purpose: NetBridgePurpose,
    },
    /// Remove a [`NetBridge`] by ID (refuses if not found).
    RemoveNetBridge { id: String },
}

impl AssemblyCommand {
    /// Whether this command needs a solved pre-command [`ResolvedAssembly`] to
    /// resolve port frames and check semantic port compatibility.
    pub fn needs_pre_resolved(&self) -> bool {
        matches!(
            self,
            Self::AddOrUpdateMate {
                check_compatibility: true,
                ..
            } | Self::ConnectPorts { .. }
        )
    }
}

/// Output from applying an [`AssemblyCommand`] to a cloned [`AssemblySpec`].
#[derive(Clone, Debug)]
pub struct AssemblyCommandResult {
    /// The validated post-command [`AssemblySpec`].
    pub spec: AssemblySpec,
    /// Primary affected entity ID (board, mate, connection, or net bridge ID).
    pub target_id: String,
    /// Semantic port compatibility report when compatibility was checked.
    pub compatibility: Option<CompatibilityReport>,
    /// Created or updated [`AssemblyMate`], when applicable.
    pub mate: Option<AssemblyMate>,
    /// Created or updated [`AssemblyConnection`], when applicable.
    pub connection: Option<AssemblyConnection>,
    /// Created or updated [`NetBridge`], when applicable.
    pub net_bridge: Option<NetBridge>,
}

/// Output from [`execute_command_with`]: the validated mutation result plus the
/// freshly solved [`ResolvedAssembly`].
#[derive(Clone, Debug)]
pub struct SolvedCommandResult {
    pub command: AssemblyCommandResult,
    pub resolved: ResolvedAssembly,
}

fn format_compat_issues(report: &CompatibilityReport) -> String {
    report
        .issues
        .iter()
        .map(|i| i.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Pure, transactional command application: clones `spec`, validates and applies
/// `cmd`, validates the resulting spec, and returns [`AssemblyCommandResult`]
/// without mutating `spec`.
pub fn apply_command(
    spec: &AssemblySpec,
    cmd: AssemblyCommand,
    pre_resolved: Option<(&ResolvedAssembly, &BTreeMap<String, &Project>)>,
) -> Result<AssemblyCommandResult, String> {
    let mut candidate = spec.clone();

    match cmd {
        AssemblyCommand::AddBoard { entry } => {
            if candidate.board(&entry.id).is_some() {
                return Err(format!("board '{}' already exists", entry.id));
            }
            let target_id = entry.id.clone();
            candidate.boards.push(entry);
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::RemoveBoard { board_id } => {
            if candidate.board(&board_id).is_none() {
                return Err(format!("Board '{board_id}' not found"));
            }
            candidate.boards.retain(|b| b.id != board_id);
            candidate.mates.retain(|m| {
                m.port_a.board_id() != Some(board_id.as_str())
                    && m.port_b.board_id() != Some(board_id.as_str())
            });
            candidate
                .connections
                .retain(|c| !c.references_board(&board_id));
            candidate
                .net_bridges
                .retain(|br| br.board_a != board_id && br.board_b != board_id);
            if !candidate.boards.is_empty() {
                candidate.validate()?;
            }
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: board_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::SetBoardPose {
            board_id,
            grounded,
            pose,
        } => {
            let entry = candidate
                .boards
                .iter_mut()
                .find(|b| b.id == board_id)
                .ok_or_else(|| format!("Board '{board_id}' not found"))?;
            entry.grounded = grounded;
            entry.initial_pose = pose;
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: board_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::UpdateBoard {
            board_id,
            title,
            prefix,
            thickness_override_nm,
            substrate,
        } => {
            let entry = candidate
                .boards
                .iter_mut()
                .find(|b| b.id == board_id)
                .ok_or_else(|| format!("Board '{board_id}' not found"))?;
            if let Some(title) = title {
                entry.title = title;
            }
            if let Some(prefix) = prefix {
                entry.prefix = prefix;
            }
            if let Some(thickness_override_nm) = thickness_override_nm {
                entry.thickness_override_nm = thickness_override_nm;
            }
            if let Some(substrate) = substrate {
                entry.substrate = substrate;
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: board_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::DetachBoardMates { board_id, pose } => {
            if candidate.board(&board_id).is_none() {
                return Err(format!("Board '{board_id}' not found"));
            }
            candidate.mates.retain(|m| {
                m.port_a.board_id() != Some(board_id.as_str())
                    && m.port_b.board_id() != Some(board_id.as_str())
            });
            if let Some(entry) = candidate.boards.iter_mut().find(|b| b.id == board_id) {
                entry.grounded = true;
                entry.initial_pose = pose;
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: board_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::AddOrUpdateMate {
            id,
            replace_existing,
            port_a,
            port_b,
            kind,
            clocking_mdeg,
            offset_nm,
            suppressed,
            unground_bodies,
            check_compatibility,
        } => {
            let compatibility = if check_compatibility {
                let (resolved, refs) = pre_resolved.ok_or_else(|| {
                    "assembly command requires solved assembly context to check mate compatibility"
                        .to_owned()
                })?;
                let rp_a = resolved.resolve_port(&port_a, refs)?;
                let rp_b = resolved.resolve_port(&port_b, refs)?;
                let compat = check_placed_port_compatibility(
                    &rp_a.local,
                    &rp_b.local,
                    CompatibilityMode::MechanicalMate { clocking_mdeg },
                );
                if !compat.compatible {
                    return Err(format!(
                        "incompatible mate ports: {}",
                        format_compat_issues(&compat)
                    ));
                }
                Some(compat)
            } else {
                None
            };

            let mate_id = match id {
                Some(explicit) => {
                    if candidate.mate(&explicit).is_some() {
                        if replace_existing {
                            candidate.mates.retain(|m| m.id != explicit);
                        } else {
                            return Err(format!(
                                "mate '{explicit}' already exists; remove it first or choose a different --id"
                            ));
                        }
                    }
                    explicit
                }
                None => candidate.next_mate_id("mate_"),
            };

            for (body_id, is_mech) in unground_bodies {
                if is_mech {
                    let mech = candidate
                        .linked_mechanicals
                        .iter_mut()
                        .find(|m| m.id == body_id)
                        .ok_or_else(|| format!("Linked mechanical '{body_id}' not found"))?;
                    mech.grounded = false;
                } else {
                    let board = candidate
                        .boards
                        .iter_mut()
                        .find(|b| b.id == body_id)
                        .ok_or_else(|| format!("Board '{body_id}' not found"))?;
                    board.grounded = false;
                }
            }

            let mate = AssemblyMate {
                id: mate_id.clone(),
                port_a,
                port_b,
                kind,
                clocking_mdeg,
                offset_nm,
                suppressed,
            };
            candidate.mates.push(mate.clone());
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: mate_id,
                compatibility,
                mate: Some(mate),
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::RemoveMate { id } => {
            let before = candidate.mates.len();
            candidate.mates.retain(|m| m.id != id);
            if candidate.mates.len() == before {
                return Err(format!("mate '{id}' not found"));
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::ConnectPorts {
            id,
            replace_existing,
            port_a,
            port_b,
            spec: build_spec,
        } => {
            let (resolved, refs) = pre_resolved.ok_or_else(|| {
                "assembly command requires solved assembly context to connect ports".to_owned()
            })?;
            let rp_a = resolved.resolve_port(&port_a, refs)?;
            let rp_b = resolved.resolve_port(&port_b, refs)?;

            let resolve_conn_id = |candidate: &mut AssemblySpec,
                                   explicit: Option<String>,
                                   prefix: &str| {
                match explicit {
                    Some(given) => {
                        if candidate.connection(&given).is_some() {
                            if replace_existing {
                                candidate.connections.retain(|c| c.id() != given);
                            } else {
                                return Err(format!(
                                    "connection '{given}' already exists; remove it first or choose a different --id"
                                ));
                            }
                        }
                        Ok(given)
                    }
                    None => Ok(candidate.next_connection_id(prefix)),
                }
            };

            let (connection, compat) = match build_spec {
                ConnectionBuildSpec::DirectMate { pin_map, isolated } => {
                    let compat = check_placed_port_compatibility(
                        &rp_a.local,
                        &rp_b.local,
                        CompatibilityMode::DirectMate {
                            clocking_mdeg: Angle::ZERO,
                        },
                    );
                    if !compat.compatible {
                        return Err(format!(
                            "incompatible direct_mate ports: {}",
                            format_compat_issues(&compat)
                        ));
                    }
                    let conn_id = resolve_conn_id(&mut candidate, id, "b2b_")?;
                    (
                        AssemblyConnection::DirectMate {
                            id: conn_id,
                            port_a,
                            port_b,
                            pin_map,
                            isolated,
                        },
                        compat,
                    )
                }
                ConnectionBuildSpec::FlexInterconnect {
                    cable_type,
                    thickness_nm,
                    min_bend_radius_nm,
                    nominal_length_nm,
                    slack_nm,
                    part_number,
                    expect_pin1_to_pin1,
                    isolated,
                } => {
                    let compat = check_placed_port_compatibility(
                        &rp_a.local,
                        &rp_b.local,
                        CompatibilityMode::FlexInterconnect {
                            cable_thickness_nm: Some(thickness_nm),
                        },
                    );
                    if !compat.compatible {
                        return Err(format!(
                            "incompatible FFC ports: {}",
                            format_compat_issues(&compat)
                        ));
                    }
                    let conn_id = resolve_conn_id(&mut candidate, id, "ffc_")?;
                    (
                        AssemblyConnection::FlexInterconnect {
                            id: conn_id,
                            port_a,
                            port_b,
                            cable_type,
                            thickness_nm,
                            min_bend_radius_nm,
                            nominal_length_nm,
                            slack_nm,
                            waypoints_nm: Vec::new(),
                            part_number,
                            expect_pin1_to_pin1,
                            isolated,
                        },
                        compat,
                    )
                }
                ConnectionBuildSpec::CableHarness {
                    name,
                    sleeve,
                    mut wires,
                    extra_termination_length_nm,
                    default_awg,
                    isolated,
                } => {
                    let compat = check_placed_port_compatibility(
                        &rp_a.local,
                        &rp_b.local,
                        CompatibilityMode::CableHarness,
                    );
                    if !compat.compatible {
                        return Err(format!(
                            "incompatible cable_harness ports: {}",
                            format_compat_issues(&compat)
                        ));
                    }
                    let conn_id = resolve_conn_id(&mut candidate, id, "harness_")?;
                    let name = name.unwrap_or_else(|| conn_id.clone());
                    if wires.is_empty() {
                        let count = rp_a.contacts.len().min(rp_b.contacts.len()).max(1);
                        for idx in 1..=count {
                            wires.push(HarnessWire {
                                wire_id: format!("W{idx}"),
                                from_port: port_a.clone(),
                                from_pin: idx.to_string(),
                                to_port: port_b.clone(),
                                to_pin: idx.to_string(),
                                awg: default_awg,
                                color: "GRY".into(),
                                signal_hint: None,
                                waypoints_override_nm: None,
                                conductor_kind: ConductorKind::DiscreteWire,
                            });
                        }
                    }
                    (
                        AssemblyConnection::CableHarness {
                            id: conn_id,
                            name,
                            wires,
                            waypoints_nm: Vec::new(),
                            extra_termination_length_nm,
                            sleeve,
                            isolated,
                        },
                        compat,
                    )
                }
            };

            let target_id = connection.id().to_owned();
            candidate.connections.push(connection.clone());
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id,
                compatibility: Some(compat),
                mate: None,
                connection: Some(connection),
                net_bridge: None,
            })
        }
        AssemblyCommand::UpsertConnection {
            editing_id,
            replace_existing,
            connection,
        } => {
            let conn_id = connection.id().to_owned();
            if let Some(orig) = editing_id {
                if let Some(slot) = candidate.connections.iter_mut().find(|c| c.id() == orig) {
                    *slot = connection.clone();
                } else {
                    candidate.connections.push(connection.clone());
                }
            } else {
                if candidate.connection(&conn_id).is_some() {
                    if replace_existing {
                        candidate.connections.retain(|c| c.id() != conn_id);
                    } else {
                        return Err(format!(
                            "connection '{conn_id}' already exists; remove it first or choose a different --id"
                        ));
                    }
                }
                candidate.connections.push(connection.clone());
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: conn_id,
                compatibility: None,
                mate: None,
                connection: Some(connection),
                net_bridge: None,
            })
        }
        AssemblyCommand::RemoveConnection { id } => {
            let before = candidate.connections.len();
            candidate.connections.retain(|c| c.id() != id);
            if candidate.connections.len() == before {
                return Err(format!("connection '{id}' not found"));
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
        AssemblyCommand::AddOrUpdateNetBridge {
            id,
            replace_existing,
            connection_id,
            board_a,
            net_a,
            board_b,
            net_b,
            purpose,
            note,
        } => {
            let bridge_id = match id.filter(|s| !s.trim().is_empty()) {
                Some(explicit) => {
                    if candidate.net_bridge(&explicit).is_some() {
                        if replace_existing {
                            candidate.net_bridges.retain(|b| b.id != explicit);
                        } else {
                            return Err(format!(
                                "net_bridge '{explicit}' already exists; remove it first or choose a different --id"
                            ));
                        }
                    }
                    explicit
                }
                None => candidate.next_bridge_id("bridge_"),
            };
            let bridge = NetBridge {
                id: bridge_id.clone(),
                connection_id,
                board_a,
                net_a,
                board_b,
                net_b,
                purpose,
                note,
            };
            candidate.net_bridges.push(bridge.clone());
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: bridge_id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: Some(bridge),
            })
        }
        AssemblyCommand::SetNetBridgePurpose { id, purpose } => {
            let bridge = candidate
                .net_bridges
                .iter_mut()
                .find(|b| b.id == id)
                .ok_or_else(|| format!("NetBridge '{id}' not found"))?;
            bridge.purpose = purpose;
            let updated = bridge.clone();
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: Some(updated),
            })
        }
        AssemblyCommand::RemoveNetBridge { id } => {
            let before = candidate.net_bridges.len();
            candidate.net_bridges.retain(|b| b.id != id);
            if candidate.net_bridges.len() == before {
                return Err(format!("net_bridge '{id}' not found"));
            }
            candidate.validate()?;
            Ok(AssemblyCommandResult {
                spec: candidate,
                target_id: id,
                compatibility: None,
                mate: None,
                connection: None,
                net_bridge: None,
            })
        }
    }
}

/// Apply `cmd` transactionally to a clone of `spec` and solve the resulting
/// assembly via `solver` (carrying any linked mechanical ports in `mech_ports`).
///
/// If compatibility checking, validation, or kinematic solving fails, `spec` is
/// untouched and the error is returned.
pub fn execute_command_with(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    mech_ports: &BTreeMap<String, Vec<PlacedPort>>,
    solver: &dyn AssemblySolver,
    cmd: AssemblyCommand,
) -> Result<SolvedCommandResult, String> {
    let pre_resolved = if cmd.needs_pre_resolved() {
        Some(ResolvedAssembly::solve_with(
            spec, projects, mech_ports, solver,
        )?)
    } else {
        None
    };
    let command = apply_command(
        spec,
        cmd,
        pre_resolved.as_ref().map(|resolved| (resolved, projects)),
    )?;
    let resolved = if command.spec.boards.is_empty() {
        ResolvedAssembly::default()
    } else {
        ResolvedAssembly::solve_with(&command.spec, projects, mech_ports, solver)?
    };
    Ok(SolvedCommandResult { command, resolved })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::AcyclicTreeSolver;
    use sparksmith_core::Engine;
    use sparksmith_core::ids::PackageTerminalId;
    use sparksmith_core::library::port::{
        EntryOrientation, Keying, MatingPort, PortContact, PortFrame, PortGender, PortInterface,
        PortOrigin,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn board_with_header_port(name: &str, gender: PortGender) -> Result<(Project, String), String> {
        let mut proj = Engine::demo().map_err(|e| e.to_string())?.project().clone();
        proj.name = name.into();
        let inst = proj
            .instances
            .first()
            .ok_or_else(|| "demo board has no instances".to_owned())?
            .clone();
        let designator = inst.designator.clone();
        let resolved =
            sparksmith_core::instances::resolve(&proj.library, &inst).map_err(|e| e.to_string())?;
        let pkg_id = resolved
            .physical
            .ok_or_else(|| "missing physical package".to_owned())?
            .package
            .id;
        let pkg = proj
            .library
            .packages
            .iter_mut()
            .find(|p| p.id == pkg_id)
            .ok_or_else(|| "missing package".to_owned())?;
        let t1 = pkg
            .definition
            .terminals
            .first()
            .map(|t| t.id)
            .unwrap_or(PackageTerminalId(1));
        let t2 = pkg.definition.terminals.get(1).map(|t| t.id).unwrap_or(t1);
        pkg.definition.ports.push(MatingPort {
            name: "hdr".into(),
            frame: PortFrame {
                origin_nm: [
                    Nm::ZERO,
                    Nm::ZERO,
                    Nm::from_mm_f64_rounded(2.0).map_err(|e| e.to_string())?,
                ],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::PinHeader {
                pitch_nm: Nm::from_mm_f64_rounded(2.54).map_err(|e| e.to_string())?,
                row_pitch_nm: None,
                rows: 1,
                columns: 2,
                gender,
                shrouded: false,
                post_length_nm: None,
            },
            keying: Keying::Polarized,
            engagement_nm: Nm::from_mm_f64_rounded(2.0).map_err(|e| e.to_string())?,
            keepout: None,
            contacts: vec![
                PortContact {
                    index: 1,
                    terminal: t1,
                    position_nm: [
                        Nm::from_mm_f64_rounded(-1.27).map_err(|e| e.to_string())?,
                        Nm::ZERO,
                        Nm::ZERO,
                    ],
                    contact_side: None,
                },
                PortContact {
                    index: 2,
                    terminal: t2,
                    position_nm: [
                        Nm::from_mm_f64_rounded(1.27).map_err(|e| e.to_string())?,
                        Nm::ZERO,
                        Nm::ZERO,
                    ],
                    contact_side: None,
                },
            ],
            external: false,
            origin: PortOrigin::Authored,
        });
        // Add a second wire-to-board port for harness tests.
        pkg.definition.ports.push(MatingPort {
            name: "wtb".into(),
            frame: PortFrame {
                origin_nm: [
                    Nm::ZERO,
                    Nm::ZERO,
                    Nm::from_mm_f64_rounded(3.0).map_err(|e| e.to_string())?,
                ],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::WireToBoard {
                family: "jst-sh".into(),
                pitch_nm: Nm::from_mm_f64_rounded(1.0).map_err(|e| e.to_string())?,
                positions: 2,
                gender: PortGender::Male,
                entry: EntryOrientation::Vertical,
            },
            keying: Keying::Polarized,
            engagement_nm: Nm::ZERO,
            keepout: None,
            contacts: vec![
                PortContact {
                    index: 1,
                    terminal: t1,
                    position_nm: [Nm::ZERO; 3],
                    contact_side: None,
                },
                PortContact {
                    index: 2,
                    terminal: t2,
                    position_nm: [
                        Nm::from_mm_f64_rounded(1.0).map_err(|e| e.to_string())?,
                        Nm::ZERO,
                        Nm::ZERO,
                    ],
                    contact_side: None,
                },
            ],
            external: false,
            origin: PortOrigin::Authored,
        });
        Ok((proj, designator))
    }

    fn sample_board_entry(id: &str, grounded: bool) -> BoardEntry {
        BoardEntry {
            id: id.into(),
            title: Some(format!("Board {id}")),
            prefix: Some(id.to_uppercase()),
            board_id: Some(id.into()),
            project_path: None,
            grounded,
            initial_pose: TransformSpec::IDENTITY,
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }
    }

    #[test]
    fn parse_port_ref_handles_component_hole_mechanical_and_invalid() -> TestResult {
        assert_eq!(
            parse_port_ref("main:J1:hdr")?,
            PortRef::component("main", "J1", "hdr")
        );
        assert_eq!(
            parse_port_ref("main:hole_4:top")?,
            PortRef::board_hole("main", BoardFeatureId(4), Layer::Top)
        );
        assert_eq!(
            parse_port_ref("main:hole_7:BOTTOM")?,
            PortRef::board_hole("main", BoardFeatureId(7), Layer::Bottom)
        );
        assert_eq!(
            parse_port_ref("mech:housing:boss_1")?,
            PortRef::mechanical("housing", "boss_1")
        );
        assert!(parse_port_ref("bad").is_err());
        assert!(parse_port_ref("main::hdr").is_err());
        assert!(parse_port_ref("mech::boss").is_err());
        assert!(parse_port_ref("main:hole_x:top").is_err());
        assert!(parse_port_ref("main:hole_1:middle").is_err());
        Ok(())
    }

    #[test]
    fn board_lifecycle_commands_validate_update_pose_and_prune_on_remove() -> TestResult {
        let (p_main, d_main) = board_with_header_port("Main", PortGender::Male)?;
        let (p_sens, d_sens) = board_with_header_port("Sensor", PortGender::Female)?;
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &p_main);
        projects.insert("sensor".to_owned(), &p_sens);
        let empty_mech = BTreeMap::new();

        let spec = AssemblySpec::new("Lifecycle", vec![sample_board_entry("main", true)]);

        // AddBoard adds sibling and rejects duplicate IDs.
        let added = execute_command_with(
            &spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::AddBoard {
                entry: sample_board_entry("sensor", true),
            },
        )?;
        assert_eq!(added.command.spec.boards.len(), 2);
        let dup_err = apply_command(
            &added.command.spec,
            AssemblyCommand::AddBoard {
                entry: sample_board_entry("sensor", true),
            },
            None,
        );
        assert!(dup_err.is_err());

        // SetBoardPose + UpdateBoard.
        let moved_pose = TransformSpec::new(
            [
                Nm::from_mm_f64_rounded(30.0)?,
                Nm::from_mm_f64_rounded(15.0)?,
                Nm::from_mm_f64_rounded(5.0)?,
            ],
            [
                Angle::ZERO,
                Angle::ZERO,
                Angle::from_degrees_f64_rounded(90.0)?,
            ],
        );
        let moved = execute_command_with(
            &added.command.spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::SetBoardPose {
                board_id: "sensor".into(),
                grounded: true,
                pose: moved_pose,
            },
        )?;
        assert_eq!(
            moved.command.spec.board("sensor").map(|b| b.initial_pose),
            Some(moved_pose)
        );
        let updated = apply_command(
            &moved.command.spec,
            AssemblyCommand::UpdateBoard {
                board_id: "sensor".into(),
                title: Some(Some("Sensor Rev B".into())),
                prefix: Some(Some("S2".into())),
                thickness_override_nm: Some(Some(Nm::from_mm_f64_rounded(1.2)?)),
                substrate: None,
            },
            None,
        )?;
        let sb = updated.spec.board("sensor").ok_or("sensor board")?;
        assert_eq!(sb.title.as_deref(), Some("Sensor Rev B"));
        assert_eq!(sb.prefix.as_deref(), Some("S2"));

        // Add mate, connection, and net bridge touching "sensor".
        let mated = execute_command_with(
            &updated.spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::AddOrUpdateMate {
                id: None,
                replace_existing: false,
                port_a: PortRef::component("main", &d_main, "hdr"),
                port_b: PortRef::component("sensor", &d_sens, "hdr"),
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::ZERO,
                offset_nm: Nm::ZERO,
                suppressed: false,
                unground_bodies: vec![("sensor".into(), false)],
                check_compatibility: true,
            },
        )?;
        assert_eq!(mated.command.target_id, "mate_1");
        assert!(
            mated
                .command
                .compatibility
                .as_ref()
                .is_some_and(|c| c.compatible)
        );
        assert!(
            !mated
                .command
                .spec
                .board("sensor")
                .is_some_and(|b| b.grounded)
        );

        let connected = execute_command_with(
            &mated.command.spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::ConnectPorts {
                id: None,
                replace_existing: false,
                port_a: PortRef::component("main", &d_main, "wtb"),
                port_b: PortRef::component("sensor", &d_sens, "wtb"),
                spec: ConnectionBuildSpec::CableHarness {
                    name: Some("Sensor Cable".into()),
                    sleeve: None,
                    wires: Vec::new(),
                    extra_termination_length_nm: Nm::new(DEFAULT_HARNESS_EXTRA_TERM_NM)?,
                    default_awg: 24,
                    isolated: false,
                },
            },
        )?;
        assert_eq!(connected.command.target_id, "harness_1");
        let bridged = execute_command_with(
            &connected.command.spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::AddOrUpdateNetBridge {
                id: None,
                replace_existing: false,
                connection_id: Some("harness_1".into()),
                board_a: "main".into(),
                net_a: "GND".into(),
                board_b: "sensor".into(),
                net_b: "AGND".into(),
                purpose: NetBridgePurpose::StarGround,
                note: Some("Star tie".into()),
            },
        )?;
        assert_eq!(bridged.command.target_id, "bridge_1");

        // RemoveBoard prunes dangling mate, connection, and net bridge cleanly.
        let mut remaining_projects = BTreeMap::new();
        remaining_projects.insert("main".to_owned(), &p_main);
        let removed = execute_command_with(
            &bridged.command.spec,
            &remaining_projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::RemoveBoard {
                board_id: "sensor".into(),
            },
        )?;
        assert_eq!(removed.command.spec.boards.len(), 1);
        assert!(removed.command.spec.mates.is_empty());
        assert!(removed.command.spec.connections.is_empty());
        assert!(removed.command.spec.net_bridges.is_empty());
        assert_eq!(removed.resolved.boards.len(), 1);
        Ok(())
    }

    #[test]
    fn compatibility_errors_and_duplicate_id_policies_are_enforced_transactionally() -> TestResult {
        // Two Male pin headers are incompatible for MechanicalMate / DirectMate.
        let (p_a, d_a) = board_with_header_port("A", PortGender::Male)?;
        let (p_b, d_b) = board_with_header_port("B", PortGender::Male)?;
        let mut projects = BTreeMap::new();
        projects.insert("a".to_owned(), &p_a);
        projects.insert("b".to_owned(), &p_b);
        let empty_mech = BTreeMap::new();

        let spec = AssemblySpec::new(
            "CompatTest",
            vec![sample_board_entry("a", true), sample_board_entry("b", true)],
        );

        let mate_err = execute_command_with(
            &spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::AddOrUpdateMate {
                id: Some("m1".into()),
                replace_existing: false,
                port_a: PortRef::component("a", &d_a, "hdr"),
                port_b: PortRef::component("b", &d_b, "hdr"),
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::ZERO,
                offset_nm: Nm::ZERO,
                suppressed: false,
                unground_bodies: Vec::new(),
                check_compatibility: true,
            },
        );
        assert!(mate_err.is_err());
        assert!(
            mate_err
                .err()
                .unwrap_or_default()
                .contains("incompatible mate ports")
        );
        assert!(spec.mates.is_empty());

        let direct_err = execute_command_with(
            &spec,
            &projects,
            &empty_mech,
            &AcyclicTreeSolver,
            AssemblyCommand::ConnectPorts {
                id: None,
                replace_existing: false,
                port_a: PortRef::component("a", &d_a, "hdr"),
                port_b: PortRef::component("b", &d_b, "hdr"),
                spec: ConnectionBuildSpec::DirectMate {
                    pin_map: PinMapMode::AutoFromGeometry,
                    isolated: false,
                },
            },
        );
        assert!(direct_err.is_err());

        // Duplicate explicit ID policy: replace_existing=false (CLI) refuses, true (automation) updates.
        let br1 = apply_command(
            &spec,
            AssemblyCommand::AddOrUpdateNetBridge {
                id: Some("br_gnd".into()),
                replace_existing: false,
                connection_id: None,
                board_a: "a".into(),
                net_a: "GND".into(),
                board_b: "b".into(),
                net_b: "DGND".into(),
                purpose: NetBridgePurpose::StarGround,
                note: None,
            },
            None,
        )?;
        assert!(
            apply_command(
                &br1.spec,
                AssemblyCommand::AddOrUpdateNetBridge {
                    id: Some("br_gnd".into()),
                    replace_existing: false,
                    connection_id: None,
                    board_a: "a".into(),
                    net_a: "GND".into(),
                    board_b: "b".into(),
                    net_b: "DGND".into(),
                    purpose: NetBridgePurpose::ShieldBond,
                    note: None,
                },
                None,
            )
            .is_err()
        );
        let br_replaced = apply_command(
            &br1.spec,
            AssemblyCommand::AddOrUpdateNetBridge {
                id: Some("br_gnd".into()),
                replace_existing: true,
                connection_id: None,
                board_a: "a".into(),
                net_a: "GND".into(),
                board_b: "b".into(),
                net_b: "DGND".into(),
                purpose: NetBridgePurpose::ShieldBond,
                note: Some("Updated".into()),
            },
            None,
        )?;
        assert_eq!(br_replaced.spec.net_bridges.len(), 1);
        assert_eq!(
            br_replaced.spec.net_bridges[0].purpose,
            NetBridgePurpose::ShieldBond
        );

        // SetNetBridgePurpose + RemoveNetBridge.
        let br_purp = apply_command(
            &br_replaced.spec,
            AssemblyCommand::SetNetBridgePurpose {
                id: "br_gnd".into(),
                purpose: NetBridgePurpose::KelvinSense,
            },
            None,
        )?;
        assert_eq!(
            br_purp.spec.net_bridges[0].purpose,
            NetBridgePurpose::KelvinSense
        );
        let br_removed = apply_command(
            &br_purp.spec,
            AssemblyCommand::RemoveNetBridge {
                id: "br_gnd".into(),
            },
            None,
        )?;
        assert!(br_removed.spec.net_bridges.is_empty());
        assert!(
            apply_command(
                &br_removed.spec,
                AssemblyCommand::RemoveNetBridge {
                    id: "br_gnd".into(),
                },
                None,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn shared_commands_guarantee_cli_automation_ui_parity() -> TestResult {
        let (p_main, d_main) = board_with_header_port("Main", PortGender::Male)?;
        let (p_sub, d_sub) = board_with_header_port("Sub", PortGender::Female)?;
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &p_main);
        projects.insert("sub".to_owned(), &p_sub);
        let empty_mech = BTreeMap::new();

        let base = AssemblySpec::new(
            "Parity",
            vec![
                sample_board_entry("main", true),
                sample_board_entry("sub", false),
            ],
        );

        let run_sequence =
            |start: &AssemblySpec, replace_existing: bool| -> Result<AssemblySpec, String> {
                let s1 = execute_command_with(
                    start,
                    &projects,
                    &empty_mech,
                    &AcyclicTreeSolver,
                    AssemblyCommand::AddOrUpdateMate {
                        id: None,
                        replace_existing,
                        port_a: parse_port_ref(&format!("main:{d_main}:hdr"))?,
                        port_b: parse_port_ref(&format!("sub:{d_sub}:hdr"))?,
                        kind: MateKind::Rigid,
                        clocking_mdeg: Angle::ZERO,
                        offset_nm: Nm::ZERO,
                        suppressed: false,
                        unground_bodies: Vec::new(),
                        check_compatibility: true,
                    },
                )?;
                let s2 = execute_command_with(
                    &s1.command.spec,
                    &projects,
                    &empty_mech,
                    &AcyclicTreeSolver,
                    AssemblyCommand::ConnectPorts {
                        id: None,
                        replace_existing,
                        port_a: parse_port_ref(&format!("main:{d_main}:hdr"))?,
                        port_b: parse_port_ref(&format!("sub:{d_sub}:hdr"))?,
                        spec: ConnectionBuildSpec::DirectMate {
                            pin_map: PinMapMode::AutoFromGeometry,
                            isolated: false,
                        },
                    },
                )?;
                let s3 = execute_command_with(
                    &s2.command.spec,
                    &projects,
                    &empty_mech,
                    &AcyclicTreeSolver,
                    AssemblyCommand::AddOrUpdateNetBridge {
                        id: None,
                        replace_existing,
                        connection_id: Some(s2.command.target_id),
                        board_a: "main".into(),
                        net_a: "GND".into(),
                        board_b: "sub".into(),
                        net_b: "DGND".into(),
                        purpose: NetBridgePurpose::StarGround,
                        note: None,
                    },
                )?;
                Ok(s3.command.spec)
            };

        let automation_spec = run_sequence(&base, true)?;
        let cli_spec = run_sequence(&base, false)?;
        assert_eq!(automation_spec, cli_spec);
        assert_eq!(automation_spec.mates.len(), 1);
        assert_eq!(automation_spec.connections.len(), 1);
        assert_eq!(automation_spec.net_bridges.len(), 1);
        Ok(())
    }
}
