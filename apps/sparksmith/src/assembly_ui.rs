//! Multi-Board Assembly Authoring & Inspector window (`project.assembly`):
//! creates, opens, edits, and saves Layout B `.sparksmith-asm.json` manifests,
//! adds/removes child `.sparksmith` boards, edits 3D parametric mates
//! (`Explicit`, `StackedBoardToBoard`, `RightAngle`, `MountingBossOffset`),
//! authors Board-to-Board, FFC/FPC Ribbon (with live `Straight` vs `FLIPPED!`
//! contact-side pin-order feedback), and Wire Harness (JST jumper cable with
//! 1:1 pin auto-fill) interconnects, displays live Cross-Board ERC & 3D
//! collision/clearance findings, exports Unified BOM & Cut-List, atomically
//! exports staged Mixed-Board Panels (`M2`), and exports 3D Studio PBR
//! Assembly `.glb` and native SolidCraft Wire Harness `.sc` files.
//!
//! Strictly uses `ui_kit::Window`, `ui_kit::button`, and `crate::kit` rows so
//! `xtask ui-containers`, `xtask ui-forms`, and `xtask raw-keys` all pass.
use crate::kit::{self, severity::Level, toast};
use crate::layer_view::{Scene3dVisibility, follow_glow_row, scene_visibility_rows};
use crate::model_scene::MechanicalDisplayMode;
use crate::pcb_renderer::{
    AssemblyGizmo, AssemblyOverlay, CollisionBox, CollisionSeverity, FollowNetGlowPreset,
    GizmoAxis, GizmoMode, KeepoutOverlay, MatingPlugOverlay, MeasureDimension, PortGizmo,
    PortGizmoStatus, SnapGuide,
};
use crate::scene::{
    AssemblyBoardInput, AssemblyDisplayOptions, AssemblyMechanicalInput, AssemblyMemberRef,
    AssemblySceneInput, MechanicalDesignCache, MechanicalOwner, SceneController,
    invert_rigid_transform,
};
use crate::shell::{Group as RibbonGroup, Ribbon, Tab as RibbonTab, Tool as RibbonTool};
use crate::viewport::surface::{Hovered, SurfaceHit, resolve_xray_surface_hit};
use sparksmith_assembly::{
    Aabb3, AssemblyCheckOptions, AssemblyCheckReport, AssemblyCommand, AssemblyCommandResult,
    AssemblyConnection, AssemblyFinding, AssemblyMate, AssemblyMaterialKind, AssemblyMeshPart,
    AssemblySpec, BoardEntry, BoardSubstrate, CableHarnessInput, CompatibilityMode,
    CompatibilityReport, ConductorKind, CrossBoardNetGraph, FLUSH_TOL_MM, FfcCableType,
    FfcPinOrder, FindingSeverity, FlexInterconnectInput, HarnessWire, MateKind, NetBridge,
    NetBridgePurpose, NetDomain, PinMapMode, PortRef, PreparedSolidMesh, ResolvedAssembly,
    ResolvedFfc, ResolvedHarness, ResolvedInterconnect, ResolvedPort, TransformSpec,
    UnifiedAssemblyBom, apply_command, bom, build_unified_bom_with_resolved,
    check_placed_port_compatibility, classify_net_name, collect_assembly_mesh_parts,
    derive_mating_plug_envelope, is_external_mating_port,
};
use sparksmith_core::fabrication::mixed_panel::MixedPanelSuggestRequest;
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{FabricationOptions, Outputs};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Project;
use sparksmith_core::units::{Angle, Nm};
use sparksmith_io::fabrication::{
    MixedPanelBoard, MixedPanelExportRequest, MixedPanelPlan, export_mixed_panel_staged,
    mixed_panel_input_fingerprint, plan_mixed_panel,
};
use sparksmith_solidcraft::SolidCraftAssemblySolver;
use sparksmith_solidcraft::export::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, WireHarnessScSpec,
    export_assembly_glb, export_wire_harness_sc,
};
use sparksmith_solidcraft::native::files::NewFile;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

/// Revision verification state for one child board in a loaded assembly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardReferenceStatus {
    Current { revision_hash: String },
    Stale { expected: String, actual: String },
    Missing { reason: String },
}

/// 3D Hub `ProjectNote` pin projected into the live Assembly Viewport.
#[derive(Clone, Debug, PartialEq)]
pub struct AssemblyNotePin {
    pub note_id: u64,
    /// Workspace assembly ID that owns this pin (prevents cross-assembly bleed).
    pub assembly_id: Option<String>,
    /// Hub assembly revision that owns this pin (`ProjectNote::assembly_rev`).
    pub assembly_rev: Option<u64>,
    pub node_key: String,
    pub local_pos_mm: [f64; 3],
    pub normal_dir: [f32; 3],
    pub author: String,
    pub body: String,
    pub resolved: bool,
}

/// User actions emitted from the Assembly UI to be handled by [`crate::app::App`].
#[derive(Clone, Debug, PartialEq)]
pub enum AssemblyUiAction {
    EnterWorkspace,
    JumpToBoard {
        board_id: String,
        net_name: Option<String>,
        connector: Option<String>,
    },
    FocusAssembly3d {
        at_mm: [f64; 3],
        member: Option<AssemblyMemberRef>,
    },
    ReturnToBoard(String),
    TriggerHolisticHubSync,
    CreateNotePin {
        node_key: String,
        local_pos_mm: [f64; 3],
        normal_dir: [f32; 3],
        body: String,
    },
    FitCamera,
}

/// One interconnect hop inside a cross-board net trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossBoardHop {
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub from_net: String,
    pub interconnect_id: String,
    pub interconnect_summary: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub to_net: String,
    pub pin_flipped: bool,
    pub missing_return_path: bool,
}

impl CrossBoardHop {
    /// Canonical single-line hop-by-hop trace representation, e.g.:
    /// `main:J1.3 (SPI_MOSI) ──[ffc1: Straight, 45.0 mm]──> daughter:J2.3 (SPI_MOSI)`
    pub fn format_trace(&self) -> String {
        format!(
            "{}:{}.{} ({}) ──[{}: {}]──> {}:{}.{} ({})",
            self.from_board,
            self.from_connector,
            self.from_pin,
            self.from_net,
            self.interconnect_id,
            self.interconnect_summary,
            self.to_board,
            self.to_connector,
            self.to_pin,
            self.to_net,
        )
    }
}

/// Enriched cross-board net entry with hop-by-hop traces and inline ERC flags.
#[derive(Clone, Debug, PartialEq)]
pub struct CrossBoardNetTrace {
    pub canonical_name: String,
    pub boards: Vec<String>,
    pub hops: Vec<CrossBoardHop>,
    pub voltage_mismatch: Option<String>,
    pub missing_return_path: bool,
    pub pin_flipped: bool,
    pub at_mm: Option<[f64; 3]>,
}

/// Compute the canonical SHA-256 revision hash of one board [`Project`].
pub fn hash_project_revision(project: &Project) -> String {
    sparksmith_hub_contract::hash::record_hash(project)
        .map(|h| h.to_string())
        .unwrap_or_else(|_| format!("rev-{}", project.name))
}

/// Active tab of the Multi-Board Assembly window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssemblyTab {
    #[default]
    BoardsMates,
    Interconnects,
    Erc3d,
    BomPanel,
}

/// Depanelization preference selector for one-click assembly mixed panelization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssemblyPanelPrefer {
    #[default]
    Auto,
    VScore,
    MouseBite,
    Hybrid,
}

impl AssemblyPanelPrefer {
    fn to_core(self) -> DepanelPreference {
        match self {
            Self::Auto => DepanelPreference::Auto,
            Self::VScore => DepanelPreference::VScore,
            Self::MouseBite => DepanelPreference::MouseBite,
            Self::Hybrid => DepanelPreference::Hybrid,
        }
    }
}

/// Mate / pose editing mode in the inline Board Mate Editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MateKindChoice {
    #[default]
    GroundedPose,
    RigidPortMate,
    CoaxialPortMate,
    PlanarFlushMate,
}

/// Inline editable state for editing one board's grounded pose or creating a port-to-port mate.
#[derive(Clone, Debug)]
pub struct MateEditorDraft {
    pub board_id: String,
    pub kind: MateKindChoice,
    pub grounded: bool,
    pub origin_mm: [String; 3],
    pub rot_deg: [String; 3],
    pub parent_board: String,
    pub parent_connector: String,
    pub parent_port: String,
    pub child_connector: String,
    pub child_port: String,
    pub offset_mm: String,
    pub clocking_deg: String,
}

impl MateEditorDraft {
    fn from_entry(
        entry: &BoardEntry,
        resolved: Option<&Transform3>,
        other_boards: &[String],
    ) -> Self {
        let default_parent = other_boards.first().cloned().unwrap_or_default();
        let (default_origin, default_rot) = resolved
            .map(|t| (t.translation, transform3_to_intrinsic_xyz_deg(t)))
            .unwrap_or((
                [
                    entry.initial_pose.origin_nm[0].to_mm_f64(),
                    entry.initial_pose.origin_nm[1].to_mm_f64(),
                    entry.initial_pose.origin_nm[2].to_mm_f64(),
                ],
                [
                    entry.initial_pose.rotation_mdeg[0].to_degrees_f64(),
                    entry.initial_pose.rotation_mdeg[1].to_degrees_f64(),
                    entry.initial_pose.rotation_mdeg[2].to_degrees_f64(),
                ],
            ));
        Self {
            board_id: entry.id.clone(),
            kind: MateKindChoice::GroundedPose,
            grounded: entry.grounded,
            origin_mm: [
                format!("{:.3}", default_origin[0]),
                format!("{:.3}", default_origin[1]),
                format!("{:.3}", default_origin[2]),
            ],
            rot_deg: [
                format!("{:.2}", default_rot[0]),
                format!("{:.2}", default_rot[1]),
                format!("{:.2}", default_rot[2]),
            ],
            parent_board: default_parent,
            parent_connector: "J1".into(),
            parent_port: "mating".into(),
            child_connector: "J1".into(),
            child_port: "mating".into(),
            offset_mm: "0.0".into(),
            clocking_deg: "0.0".into(),
        }
    }

    fn build_pose(&self) -> Result<TransformSpec, String> {
        let origin_nm = [
            parse_nm_mm(&self.origin_mm[0], "Origin X")?,
            parse_nm_mm(&self.origin_mm[1], "Origin Y")?,
            parse_nm_mm(&self.origin_mm[2], "Origin Z")?,
        ];
        let rotation_mdeg = [
            parse_angle_deg(&self.rot_deg[0], "Rotation X")?,
            parse_angle_deg(&self.rot_deg[1], "Rotation Y")?,
            parse_angle_deg(&self.rot_deg[2], "Rotation Z")?,
        ];
        Ok(TransformSpec::new(origin_nm, rotation_mdeg))
    }

    fn build_mate(&self, mate_id: String) -> Result<AssemblyMate, String> {
        if self.parent_board.trim().is_empty() {
            return Err("Select a parent board for the port mate".into());
        }
        let kind = match self.kind {
            MateKindChoice::RigidPortMate => MateKind::Rigid,
            MateKindChoice::CoaxialPortMate => MateKind::Coaxial,
            MateKindChoice::PlanarFlushMate => MateKind::PlanarFlush,
            MateKindChoice::GroundedPose => MateKind::Rigid,
        };
        let clocking_mdeg = parse_angle_deg(&self.clocking_deg, "Clocking")?;
        let offset_nm = parse_nm_mm(&self.offset_mm, "Axial offset")?;
        Ok(AssemblyMate {
            id: mate_id,
            port_a: PortRef::component(
                self.parent_board.trim(),
                self.parent_connector.trim(),
                self.parent_port.trim(),
            ),
            port_b: PortRef::component(
                self.board_id.trim(),
                self.child_connector.trim(),
                self.child_port.trim(),
            ),
            kind,
            clocking_mdeg,
            offset_nm,
            suppressed: false,
        })
    }
}

/// Kind selector in the Add / Edit Connection form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterconnectKindChoice {
    #[default]
    WireHarness,
    FfcRibbon,
    BoardToBoard,
}

/// Pin-mapping selector for DirectMate connections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum B2bPinMapChoice {
    #[default]
    AutoFromGeometry,
    OneToOne,
    Reversed,
}

/// Editable single wire row inside the Cable Harness authoring form.
#[derive(Clone, Debug)]
pub struct WireRowDraft {
    pub wire_id: String,
    pub from_board: String,
    pub from_connector: String,
    pub from_port: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_port: String,
    pub to_pin: String,
    pub awg: String,
    pub color: String,
}

/// Editable Add / Edit Connection draft form.
#[derive(Clone, Debug)]
pub struct InterconnectEditorDraft {
    /// Original ID if editing an existing connection; `None` when adding new.
    pub editing_id: Option<String>,
    pub kind: InterconnectKindChoice,
    pub id: String,
    pub isolated: bool,
    // Shared board/connector/port A & B fields
    pub board_a: String,
    pub connector_a: String,
    pub port_a: String,
    pub board_b: String,
    pub connector_b: String,
    pub port_b: String,
    // DirectMate fields
    pub b2b_pin_map: B2bPinMapChoice,
    // FlexInterconnect (FFC/FPC) fields — contact sides & pitch come from MatingPorts!
    pub cable_type: FfcCableType,
    pub nominal_length_mm: String,
    pub min_bend_radius_mm: String,
    pub expect_pin1_to_pin1: bool,
    // CableHarness fields
    pub harness_name: String,
    pub harness_sleeve: String,
    pub harness_termination_mm: String,
    pub harness_default_awg: String,
    pub wires: Vec<WireRowDraft>,
}

const DEFAULT_WIRE_COLORS: [&str; 8] = ["RED", "BLK", "YEL", "GRN", "BLU", "WHT", "ORG", "VIO"];

impl InterconnectEditorDraft {
    fn new_default(loaded: &LoadedAssembly, kind: InterconnectKindChoice) -> Self {
        let b1 = loaded
            .spec
            .boards
            .first()
            .map(|b| b.id.clone())
            .unwrap_or_default();
        let b2 = loaded
            .spec
            .boards
            .get(1)
            .map(|b| b.id.clone())
            .unwrap_or_else(|| b1.clone());
        let c1 = board_connector_designators(loaded.projects.get(&b1))
            .into_iter()
            .next()
            .unwrap_or_else(|| "J1".into());
        let c2 = board_connector_designators(loaded.projects.get(&b2))
            .into_iter()
            .next()
            .unwrap_or_else(|| "J1".into());
        let default_port = match kind {
            InterconnectKindChoice::FfcRibbon => "ffc_slot".to_owned(),
            InterconnectKindChoice::WireHarness | InterconnectKindChoice::BoardToBoard => {
                "mating".to_owned()
            }
        };
        let next_idx = loaded.spec.connections.len() + 1;
        let id = match kind {
            InterconnectKindChoice::WireHarness => loaded.spec.next_connection_id("harness-"),
            InterconnectKindChoice::FfcRibbon => loaded.spec.next_connection_id("ffc-"),
            InterconnectKindChoice::BoardToBoard => loaded.spec.next_connection_id("b2b-"),
        };
        let default_wire = WireRowDraft {
            wire_id: "W1".into(),
            from_board: b1.clone(),
            from_connector: c1.clone(),
            from_port: default_port.clone(),
            from_pin: "1".into(),
            to_board: b2.clone(),
            to_connector: c2.clone(),
            to_port: default_port.clone(),
            to_pin: "1".into(),
            awg: "26".into(),
            color: "RED".into(),
        };
        Self {
            editing_id: None,
            kind,
            id,
            isolated: false,
            board_a: b1,
            connector_a: c1,
            port_a: default_port.clone(),
            board_b: b2,
            connector_b: c2,
            port_b: default_port,
            b2b_pin_map: B2bPinMapChoice::AutoFromGeometry,
            cable_type: FfcCableType::SameSideTypeA,
            nominal_length_mm: "50.0".into(),
            min_bend_radius_mm: "2.0".into(),
            expect_pin1_to_pin1: true,
            harness_name: format!("JST Jumper {next_idx}"),
            harness_sleeve: String::new(),
            harness_termination_mm: "10.0".into(),
            harness_default_awg: "26".into(),
            wires: vec![default_wire],
        }
    }

    fn from_connection(conn: &AssemblyConnection, loaded: &LoadedAssembly) -> Self {
        let mut draft = match conn {
            AssemblyConnection::CableHarness { .. } => {
                Self::new_default(loaded, InterconnectKindChoice::WireHarness)
            }
            AssemblyConnection::FlexInterconnect { .. } => {
                Self::new_default(loaded, InterconnectKindChoice::FfcRibbon)
            }
            AssemblyConnection::DirectMate { .. } => {
                Self::new_default(loaded, InterconnectKindChoice::BoardToBoard)
            }
        };
        draft.editing_id = Some(conn.id().to_owned());
        draft.id = conn.id().to_owned();
        let split_port = |pr: &PortRef| -> (String, String, String) {
            match pr {
                PortRef::Component {
                    board,
                    designator,
                    port,
                } => (board.clone(), designator.clone(), port.clone()),
                PortRef::BoardHole { board, .. } => {
                    (board.clone(), String::new(), pr.display_label())
                }
                PortRef::Mechanical { mechanical, port } => {
                    (mechanical.clone(), String::new(), port.clone())
                }
                PortRef::FaceFrame { body, .. } => {
                    (body.clone(), String::new(), pr.display_label())
                }
            }
        };
        match conn {
            AssemblyConnection::DirectMate {
                port_a,
                port_b,
                pin_map,
                isolated,
                ..
            } => {
                draft.kind = InterconnectKindChoice::BoardToBoard;
                let (ba, ca, pa) = split_port(port_a);
                let (bb, cb, pb) = split_port(port_b);
                draft.board_a = ba;
                draft.connector_a = ca;
                draft.port_a = pa;
                draft.board_b = bb;
                draft.connector_b = cb;
                draft.port_b = pb;
                draft.b2b_pin_map = match pin_map {
                    PinMapMode::AutoFromGeometry => B2bPinMapChoice::AutoFromGeometry,
                    PinMapMode::Reversed => B2bPinMapChoice::Reversed,
                    PinMapMode::OneToOne | PinMapMode::Explicit(_) => B2bPinMapChoice::OneToOne,
                };
                draft.isolated = *isolated;
            }
            AssemblyConnection::FlexInterconnect {
                port_a,
                port_b,
                cable_type,
                min_bend_radius_nm,
                nominal_length_nm,
                expect_pin1_to_pin1,
                isolated,
                ..
            } => {
                draft.kind = InterconnectKindChoice::FfcRibbon;
                let (ba, ca, pa) = split_port(port_a);
                let (bb, cb, pb) = split_port(port_b);
                draft.board_a = ba;
                draft.connector_a = ca;
                draft.port_a = pa;
                draft.board_b = bb;
                draft.connector_b = cb;
                draft.port_b = pb;
                draft.cable_type = *cable_type;
                draft.nominal_length_mm = nominal_length_nm
                    .map(|n| format!("{:.1}", n.to_mm_f64()))
                    .unwrap_or_default();
                draft.min_bend_radius_mm = format!("{:.2}", min_bend_radius_nm.to_mm_f64());
                draft.expect_pin1_to_pin1 = *expect_pin1_to_pin1;
                draft.isolated = *isolated;
            }
            AssemblyConnection::CableHarness {
                name,
                wires,
                extra_termination_length_nm,
                sleeve,
                isolated,
                ..
            } => {
                draft.kind = InterconnectKindChoice::WireHarness;
                draft.harness_name = name.clone();
                draft.harness_sleeve = sleeve.clone().unwrap_or_default();
                draft.harness_termination_mm =
                    format!("{:.1}", extra_termination_length_nm.to_mm_f64());
                draft.isolated = *isolated;
                if let Some(first) = wires.first() {
                    let (ba, ca, pa) = split_port(&first.from_port);
                    let (bb, cb, pb) = split_port(&first.to_port);
                    draft.board_a = ba;
                    draft.connector_a = ca;
                    draft.port_a = pa;
                    draft.board_b = bb;
                    draft.connector_b = cb;
                    draft.port_b = pb;
                    draft.harness_default_awg = first.awg.to_string();
                }
                draft.wires = wires
                    .iter()
                    .map(|w| {
                        let (ba, ca, pa) = split_port(&w.from_port);
                        let (bb, cb, pb) = split_port(&w.to_port);
                        WireRowDraft {
                            wire_id: w.wire_id.clone(),
                            from_board: ba,
                            from_connector: ca,
                            from_port: pa,
                            from_pin: w.from_pin.clone(),
                            to_board: bb,
                            to_connector: cb,
                            to_port: pb,
                            to_pin: w.to_pin.clone(),
                            awg: w.awg.to_string(),
                            color: w.color.clone(),
                        }
                    })
                    .collect();
            }
        }
        draft
    }

    fn autofill_harness_one_to_one(&mut self, projects: &BTreeMap<String, Project>) {
        let pins_a = connector_pin_numbers(projects.get(&self.board_a), &self.connector_a);
        let pins_b = connector_pin_numbers(projects.get(&self.board_b), &self.connector_b);
        let count = match (pins_a.len(), pins_b.len()) {
            (a, b) if a > 0 && b > 0 => a.min(b),
            (a, 0) if a > 0 => a,
            (0, b) if b > 0 => b,
            _ => 4,
        };
        let awg = self.harness_default_awg.trim().to_owned();
        let awg = if awg.is_empty() { "26".to_owned() } else { awg };
        let mut wires = Vec::with_capacity(count);
        for idx in 0..count {
            let from_pin = pins_a
                .get(idx)
                .cloned()
                .unwrap_or_else(|| (idx + 1).to_string());
            let to_pin = pins_b
                .get(idx)
                .cloned()
                .unwrap_or_else(|| (idx + 1).to_string());
            let color = DEFAULT_WIRE_COLORS[idx % DEFAULT_WIRE_COLORS.len()].to_owned();
            wires.push(WireRowDraft {
                wire_id: format!("W{}", idx + 1),
                from_board: self.board_a.clone(),
                from_connector: self.connector_a.clone(),
                from_port: self.port_a.clone(),
                from_pin,
                to_board: self.board_b.clone(),
                to_connector: self.connector_b.clone(),
                to_port: self.port_b.clone(),
                to_pin,
                awg: awg.clone(),
                color,
            });
        }
        self.wires = wires;
    }

    fn build_flex_connection(&self) -> Result<AssemblyConnection, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Connection ID cannot be empty".into());
        }
        let min_bend_radius_nm = parse_pos_nm_mm(&self.min_bend_radius_mm, "Min bend radius")?;
        let nominal_length_nm = if self.nominal_length_mm.trim().is_empty() {
            None
        } else {
            Some(parse_pos_nm_mm(&self.nominal_length_mm, "Nominal length")?)
        };
        Ok(AssemblyConnection::FlexInterconnect {
            id: id.to_owned(),
            port_a: PortRef::component(
                self.board_a.trim(),
                self.connector_a.trim(),
                self.port_a.trim(),
            ),
            port_b: PortRef::component(
                self.board_b.trim(),
                self.connector_b.trim(),
                self.port_b.trim(),
            ),
            cable_type: self.cable_type,
            thickness_nm: Nm::try_new(300_000).unwrap_or(Nm::ZERO),
            min_bend_radius_nm,
            nominal_length_nm,
            slack_nm: Nm::try_new(8_000_000).unwrap_or(Nm::ZERO),
            waypoints_nm: Vec::new(),
            part_number: None,
            expect_pin1_to_pin1: self.expect_pin1_to_pin1,
            isolated: self.isolated,
        })
    }

    fn build_connection(&self) -> Result<AssemblyConnection, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Connection ID cannot be empty".into());
        }
        match self.kind {
            InterconnectKindChoice::BoardToBoard => Ok(AssemblyConnection::DirectMate {
                id: id.to_owned(),
                port_a: PortRef::component(
                    self.board_a.trim(),
                    self.connector_a.trim(),
                    self.port_a.trim(),
                ),
                port_b: PortRef::component(
                    self.board_b.trim(),
                    self.connector_b.trim(),
                    self.port_b.trim(),
                ),
                pin_map: match self.b2b_pin_map {
                    B2bPinMapChoice::AutoFromGeometry => PinMapMode::AutoFromGeometry,
                    B2bPinMapChoice::OneToOne => PinMapMode::OneToOne,
                    B2bPinMapChoice::Reversed => PinMapMode::Reversed,
                },
                isolated: self.isolated,
            }),
            InterconnectKindChoice::FfcRibbon => self.build_flex_connection(),
            InterconnectKindChoice::WireHarness => {
                if self.wires.is_empty() {
                    return Err("Add at least one wire to the harness".into());
                }
                let name = if self.harness_name.trim().is_empty() {
                    id.to_owned()
                } else {
                    self.harness_name.trim().to_owned()
                };
                let extra_termination_length_nm =
                    parse_nm_mm(&self.harness_termination_mm, "Termination allowance")?;
                let sleeve = {
                    let s = self.harness_sleeve.trim();
                    (!s.is_empty()).then(|| s.to_owned())
                };
                let mut wires = Vec::with_capacity(self.wires.len());
                for w in &self.wires {
                    let awg: u8 = w
                        .awg
                        .trim()
                        .parse()
                        .map_err(|_| format!("Wire '{}' AWG must be 1–40", w.wire_id))?;
                    wires.push(HarnessWire {
                        wire_id: w.wire_id.trim().to_owned(),
                        from_port: PortRef::component(
                            w.from_board.trim(),
                            w.from_connector.trim(),
                            w.from_port.trim(),
                        ),
                        from_pin: w.from_pin.trim().to_owned(),
                        to_port: PortRef::component(
                            w.to_board.trim(),
                            w.to_connector.trim(),
                            w.to_port.trim(),
                        ),
                        to_pin: w.to_pin.trim().to_owned(),
                        awg,
                        color: w.color.trim().to_owned(),
                        signal_hint: None,
                        waypoints_override_nm: None,
                        conductor_kind: ConductorKind::DiscreteWire,
                    });
                }
                Ok(AssemblyConnection::CableHarness {
                    id: id.to_owned(),
                    name,
                    wires,
                    waypoints_nm: Vec::new(),
                    extra_termination_length_nm,
                    sleeve,
                    isolated: self.isolated,
                })
            }
        }
    }
}

/// Loaded multi-board assembly workspace snapshot.
pub struct LoadedAssembly {
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub spec: AssemblySpec,
    pub projects: BTreeMap<String, Project>,
    pub drafts: BTreeMap<String, Drafts>,
    /// Canonical board revision hash per occurrence ID (`occurrence_id -> sha256`).
    pub board_revisions: BTreeMap<String, String>,
    /// Per-occurrence pinned reference status (`Current`, `Stale`, or `Missing`).
    pub board_statuses: BTreeMap<String, BoardReferenceStatus>,
    /// Explicit validation or 3D mate/ERC/BOM solver failure, if any.
    /// Non-empty `solve_error` blocks BOM/panel/GLB/Hub release fail-closed.
    pub solve_error: Option<String>,
    pub resolved: ResolvedAssembly,
    pub report: AssemblyCheckReport,
    pub unified_bom: UnifiedAssemblyBom,
}

impl LoadedAssembly {
    /// Resolve an assembly placement's immutable `occurrence_id` (`BoardEntry::id`)
    /// to its referenced workspace `board_id` via the typed [`BoardEntry::source_ref`].
    pub fn resolve_occurrence_board_id(&self, occurrence_id: &str) -> Result<String, String> {
        let entry = self
            .spec
            .board(occurrence_id)
            .ok_or_else(|| format!("Assembly placement '{occurrence_id}' not found."))?;
        match entry.source_ref() {
            Some(sparksmith_assembly::BoardSourceRef::ContainerBoard { board_id }) => {
                Ok(board_id.to_owned())
            }
            Some(sparksmith_assembly::BoardSourceRef::ExternalProject {
                project_path,
                board_id,
            }) => board_id.map(str::to_owned).ok_or_else(|| {
                format!(
                    "Placement '{occurrence_id}' references external project '{project_path}', which is not a board in the active workspace."
                )
            }),
            None => Err(format!(
                "Placement '{occurrence_id}' does not declare a valid board source."
            )),
        }
    }

    /// Return every board reference that is missing or stale (blocks release / Hub sync).
    pub fn missing_or_stale_boards(&self) -> Vec<(String, String)> {
        let mut issues = Vec::new();
        for entry in &self.spec.boards {
            match self.board_statuses.get(&entry.id) {
                Some(BoardReferenceStatus::Current { .. }) => {
                    if !self.projects.contains_key(&entry.id) {
                        issues.push((
                            entry.id.clone(),
                            format!("Pinned board '{}' is not loaded.", entry.id),
                        ));
                    }
                }
                Some(BoardReferenceStatus::Stale { expected, actual }) => {
                    issues.push((
                        entry.id.clone(),
                        format!(
                            "Pinned board '{}' is stale (expected {}, live {}).",
                            entry.id,
                            &expected[..expected.len().min(10)],
                            &actual[..actual.len().min(10)]
                        ),
                    ));
                }
                Some(BoardReferenceStatus::Missing { reason }) => {
                    issues.push((entry.id.clone(), reason.clone()));
                }
                None => {
                    if !self.projects.contains_key(&entry.id) {
                        issues.push((
                            entry.id.clone(),
                            format!("Pinned board '{}' is missing from workspace.", entry.id),
                        ));
                    }
                }
            }
        }
        issues
    }

    /// Fail-closed release gate enforced before BOM export, panelization,
    /// `.glb`/`.sc` export, and Hub sync. Refuses whenever boards are empty,
    /// any pinned board is missing or stale, or validation/solving failed.
    pub fn check_release_ready(&self) -> Result<(), String> {
        if self.spec.boards.is_empty() {
            return Err("Add at least one child board before exporting or releasing.".into());
        }
        let issues = self.missing_or_stale_boards();
        if !issues.is_empty() {
            let details: Vec<String> = issues.into_iter().map(|(_, msg)| msg).collect();
            return Err(format!(
                "Export blocked — missing or stale pinned board reference(s): {}",
                details.join(" | ")
            ));
        }
        if let Some(err) = &self.solve_error {
            return Err(format!(
                "Export blocked — assembly validation or solver failed: {err}"
            ));
        }
        self.spec.validate()?;
        if self.resolved.boards.len() != self.spec.boards.len() {
            return Err("Export blocked — one or more boards could not be resolved in 3D.".into());
        }
        Ok(())
    }
}

const MAX_ASSEMBLY_UNDO_STEPS: usize = 128;

/// Snapshot of one removed/added board's loaded payload so undoing `remove_board`
/// (or redoing `add_board`) restores projects, drafts, revisions, and statuses cleanly.
#[derive(Clone, Debug)]
struct BoardUndoPayload {
    project: Project,
    drafts: Drafts,
    revision: Option<String>,
    status: Option<BoardReferenceStatus>,
}

#[derive(Clone, Debug)]
struct AssemblyUndoEntry {
    label: String,
    spec: AssemblySpec,
    restored_boards: BTreeMap<String, BoardUndoPayload>,
}

/// One picked entity in Assembly 3D Measure mode (unexploded assembly coords).
#[derive(Clone, Debug, PartialEq)]
pub struct MeasurePick {
    pub label: String,
    pub body_id: String,
    pub is_mechanical: bool,
    /// Unexploded assembly-space pick / anchor point (mm).
    pub point_mm: [f64; 3],
    /// Unexploded assembly-space unit outward normal.
    pub normal: [f64; 3],
    /// Unexploded assembly-space reference tangent (+X).
    pub index_axis: [f64; 3],
    /// Whether this entity carries a well-defined planar normal.
    pub is_planar: bool,
    /// Ready-to-commit [`PortRef`] in the owning rigid body's local frame.
    pub port_ref: PortRef,
    /// Optional unexploded assembly-space triangles of the picked B-Rep face
    /// for exact face-to-face / point-to-face Euclidean witness distance.
    pub face_triangles: Vec<[[f64; 3]; 3]>,
}

/// Exact 3D measurement readout between two [`MeasurePick`]s in unexploded
/// assembly coordinates (mm).
#[derive(Clone, Debug, PartialEq)]
pub struct MeasureResult {
    pub pick_a: MeasurePick,
    pub pick_b: MeasurePick,
    /// Closest witness point on entity A (unexploded assembly mm).
    pub witness_a_mm: [f64; 3],
    /// Closest witness point on entity B (unexploded assembly mm).
    pub witness_b_mm: [f64; 3],
    /// Exact Euclidean minimum distance `|witness_b - witness_a|` (mm).
    pub distance_mm: f64,
    /// Orthogonal components `witness_b - witness_a` (`[ΔX, ΔY, ΔZ]` mm).
    pub delta_mm: [f64; 3],
    /// True when both picked faces are parallel planes.
    pub parallel_planes: bool,
}

impl MeasureResult {
    /// Formatted viewport midpoint pill (`d = 12.40 mm · ΔX 0.00  ΔY 4.20  ΔZ 11.67`).
    pub fn pill_label(&self) -> String {
        format!(
            "d = {:.2} mm · ΔX {:.2}  ΔY {:.2}  ΔZ {:.2}",
            self.distance_mm,
            self.delta_mm[0].abs(),
            self.delta_mm[1].abs(),
            self.delta_mm[2].abs(),
        )
    }
}

/// Draft form state for "Convert to Driving Mate…" in the Measure readout card.
#[derive(Clone, Debug)]
pub struct MeasureDrivingMateDraft {
    pub open: bool,
    pub kind: MateKind,
    pub offset_mm_input: String,
    /// When both bodies are grounded, `true` ungrounds body A; `false` ungrounds body B.
    pub move_body_a: bool,
}

impl Default for MeasureDrivingMateDraft {
    fn default() -> Self {
        Self {
            open: false,
            kind: MateKind::PlanarFlush,
            offset_mm_input: "0.000".into(),
            move_body_a: false,
        }
    }
}

/// Draft form state for adding a cross-board [`NetBridge`] in the Assembly Inspector.
#[derive(Clone, Debug, Default)]
pub struct NetBridgeDraft {
    pub board_a: String,
    pub net_a: String,
    pub board_b: String,
    pub net_b: String,
    pub purpose: NetBridgePurpose,
    pub note: String,
}

/// Persistent UI state for the Multi-Board Assembly Authoring & Inspector window
/// and the live interactive 3D `Workspace::Assembly` view.
pub struct AssemblyInspectorState {
    pub open: bool,
    /// True when the full-window live 3D `Workspace::Assembly` mode is active.
    pub workspace_active: bool,
    /// Selected workspace assembly manifest ID (`ProjectWorkspace::assemblies[i].id`).
    pub active_assembly_id: Option<String>,
    pub tab: AssemblyTab,
    pub path_input: String,
    pub add_board_path_input: String,
    pub export_dir_input: String,
    pub panel_prefer: AssemblyPanelPrefer,
    pub panel_include_odb: bool,
    pub loaded: Option<LoadedAssembly>,
    pub panel_plan: Option<MixedPanelPlan>,
    pub mate_editor: Option<MateEditorDraft>,
    pub ic_editor: Option<InterconnectEditorDraft>,
    pub status_note: Option<String>,
    pub error: Option<String>,
    pub written_files: Vec<String>,
    // --- Live 3D Assembly Viewport state (S3 + S4 + beta.3 Wave 4 + Track G) ---
    pub explode_fraction: f32,
    pub mechanical_mode: MechanicalDisplayMode,
    pub show_collision_aabbs: bool,
    pub show_3d_notes: bool,
    pub show_ports: bool,
    /// Shared 3D visibility layers (`Boards & Components`, `Harnesses & Interconnects`,
    /// `Mating Connectors & Plug Envelopes` OFF by default, `Port Gizmos`, `Keepouts`, `Dimensions`).
    pub visibility: Scene3dVisibility,
    /// Explicit opt-in mating-plug vs. enclosure collision check (`false` by default).
    pub check_mating_plugs: bool,
    /// Selectable metallic HDR glow preset for Follow-the-Net X-Ray (`MoltenCopper` default).
    pub follow_net_glow: FollowNetGlowPreset,
    pub mate_connect_mode: bool,
    pub selected_port_a: Option<PortRef>,
    pub hovered_port: Option<PortRef>,
    pub measure_mode: bool,
    pub measure_pick_a: Option<MeasurePick>,
    pub measure_result: Option<MeasureResult>,
    pub measure_mate_draft: MeasureDrivingMateDraft,
    pub selected_cross_net_idx: Option<usize>,
    pub selected_net_pick_id: Option<u64>,
    pub follow_net_xray: bool,
    pub bridge_draft: NetBridgeDraft,
    pub gizmo_mode: GizmoMode,
    pub gizmo_active_axis: Option<GizmoAxis>,
    pub gizmo_hovered_axis: Option<GizmoAxis>,
    pub selected_member: Option<AssemblyMemberRef>,
    pub isolated_board: Option<String>,
    pub snap_guide: Option<SnapGuide>,
    pub hub_notes: Vec<AssemblyNotePin>,
    pub rolled_up_bom: Option<sparksmith_assist::hub_org::RolledUpBom>,
    pub last_hub_assembly_rev: Option<u64>,
    pub hub_sync_busy: bool,
    pub hub_sync_stage: Option<String>,
    /// Explicit non-fatal warning when an assembly snapshot committed on Hub
    /// but follow-up BOM or 3D note retrieval failed.
    pub hub_sync_warning: Option<String>,
    pub hub_project_input: String,
    pub draft_note_body: String,
    pub pending_actions: Vec<AssemblyUiAction>,
    gizmo_drag_prev: Option<egui::Pos2>,
    gizmo_drag_undo_recorded: bool,
    /// Cache key bound to `(document_epoch, workspace_generation, active_engine_rev, active_assembly_id)`.
    workspace_synced_key: Option<(u64, u64, u64, Option<String>)>,
    /// True when a workspace-backed assembly has edits waiting to be committed
    /// into `ProjectWorkspace::extra_entries`.
    pending_workspace_commit: bool,
    undo_stack: Vec<AssemblyUndoEntry>,
    redo_stack: Vec<AssemblyUndoEntry>,
    picking_file: Option<Receiver<Option<PathBuf>>>,
    picking_save_as: Option<Receiver<Option<PathBuf>>>,
    picking_add_board: Option<Receiver<Option<PathBuf>>>,
    picking_export_dir: Option<Receiver<Option<PathBuf>>>,
    mechanical_cache: MechanicalDesignCache,
    container_mechanical_entries: BTreeMap<String, sparksmith_core::model::PreservedEntry>,
    container_mechanical_manifest: Vec<(String, String)>,
}

impl Default for AssemblyInspectorState {
    fn default() -> Self {
        Self {
            open: false,
            workspace_active: false,
            active_assembly_id: None,
            tab: AssemblyTab::BoardsMates,
            path_input: String::new(),
            add_board_path_input: String::new(),
            export_dir_input: String::new(),
            panel_prefer: AssemblyPanelPrefer::Auto,
            panel_include_odb: false,
            loaded: None,
            panel_plan: None,
            mate_editor: None,
            ic_editor: None,
            status_note: None,
            error: None,
            written_files: Vec::new(),
            explode_fraction: 0.0,
            mechanical_mode: MechanicalDisplayMode::XRay,
            show_collision_aabbs: true,
            show_3d_notes: true,
            show_ports: false,
            visibility: Scene3dVisibility::default(),
            check_mating_plugs: false,
            follow_net_glow: FollowNetGlowPreset::default(),
            mate_connect_mode: false,
            selected_port_a: None,
            hovered_port: None,
            measure_mode: false,
            measure_pick_a: None,
            measure_result: None,
            measure_mate_draft: MeasureDrivingMateDraft::default(),
            selected_cross_net_idx: None,
            selected_net_pick_id: None,
            follow_net_xray: false,
            bridge_draft: NetBridgeDraft::default(),
            gizmo_mode: GizmoMode::None,
            gizmo_active_axis: None,
            gizmo_hovered_axis: None,
            selected_member: None,
            isolated_board: None,
            snap_guide: None,
            hub_notes: Vec::new(),
            rolled_up_bom: None,
            last_hub_assembly_rev: None,
            hub_sync_busy: false,
            hub_sync_stage: None,
            hub_sync_warning: None,
            hub_project_input: String::new(),
            draft_note_body: String::new(),
            pending_actions: Vec::new(),
            gizmo_drag_prev: None,
            gizmo_drag_undo_recorded: false,
            workspace_synced_key: None,
            pending_workspace_commit: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            picking_file: None,
            picking_save_as: None,
            picking_add_board: None,
            picking_export_dir: None,
            mechanical_cache: MechanicalDesignCache::default(),
            container_mechanical_entries: BTreeMap::new(),
            container_mechanical_manifest: Vec::new(),
        }
    }
}

impl AssemblyInspectorState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Completely reset all document-scoped assembly state when replacing or
    /// opening another project so Project A's scene, notes, edits, and Hub
    /// destination never leak into Project B.
    pub fn reset_for_document(&mut self) {
        *self = Self::default();
    }

    /// Select a specific embedded workspace assembly by its manifest `id`
    /// (e.g. clicking Assembly #2 in the Browser). Never falls back to index 0.
    pub fn select_workspace_assembly(&mut self, assembly_id: &str) {
        if self.active_assembly_id.as_deref() == Some(assembly_id)
            && self.loaded.as_ref().is_some_and(|l| l.path.is_none())
        {
            return;
        }
        self.active_assembly_id = Some(assembly_id.to_owned());
        self.loaded = None;
        self.workspace_synced_key = None;
        self.pending_workspace_commit = false;
        self.panel_plan = None;
        self.mate_editor = None;
        self.ic_editor = None;
        self.selected_member = None;
        self.selected_cross_net_idx = None;
        self.selected_net_pick_id = None;
        self.follow_net_xray = false;
        self.selected_port_a = None;
        self.hovered_port = None;
        self.isolated_board = None;
        self.snap_guide = None;
        self.gizmo_active_axis = None;
        self.gizmo_hovered_axis = None;
        self.gizmo_drag_prev = None;
        self.gizmo_drag_undo_recorded = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.hub_notes
            .retain(|pin| pin.assembly_id.as_deref() == Some(assembly_id));
        self.rolled_up_bom = None;
        self.last_hub_assembly_rev = None;
        self.hub_sync_warning = None;
        self.error = None;
        self.status_note = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn push_undo_entry(&mut self, entry: AssemblyUndoEntry) {
        if self.undo_stack.len() >= MAX_ASSEMBLY_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(entry);
        self.redo_stack.clear();
    }

    fn apply_assembly_command(
        &mut self,
        cmd: AssemblyCommand,
        undo_label: Option<String>,
        clear_panel_plan: bool,
    ) -> Result<AssemblyCommandResult, String> {
        let (prev_spec, cmd_result) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let refs: BTreeMap<String, &Project> = loaded
                .projects
                .iter()
                .map(|(k, v)| (k.clone(), v))
                .collect();
            let result = apply_command(&loaded.spec, cmd, Some((&loaded.resolved, &refs)))?;
            (loaded.spec.clone(), result)
        };
        let (resolved, report, unified_bom) = self.solve_candidate_on_loaded(&cmd_result.spec)?;
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        loaded.spec = cmd_result.spec.clone();
        loaded.resolved = resolved;
        loaded.report = report;
        loaded.unified_bom = unified_bom;
        loaded.solve_error = None;
        loaded.dirty = true;
        if let Some(label) = undo_label {
            self.push_undo_entry(AssemblyUndoEntry {
                label,
                spec: prev_spec,
                restored_boards: BTreeMap::new(),
            });
        }
        self.mark_mutated();
        if clear_panel_plan {
            self.panel_plan = None;
        }
        self.error = None;
        Ok(cmd_result)
    }

    fn mark_mutated(&mut self) {
        if let Some(loaded) = self.loaded.as_mut() {
            loaded.dirty = true;
            if loaded.path.is_none() {
                self.pending_workspace_commit = true;
            }
        }
    }

    /// Clear workspace-backed dirty indicator once the enclosing `.sparksmith`
    /// project finishes saving.
    pub fn mark_workspace_saved(&mut self) {
        if let Some(loaded) = self.loaded.as_mut()
            && loaded.path.is_none()
            && !self.pending_workspace_commit
        {
            loaded.dirty = false;
        }
    }

    /// Undo the most recent assembly edit (board add/remove, placement/mate,
    /// detach, interconnect, or metadata edit) transactionally: solves the
    /// candidate snapshot BEFORE popping `undo_stack`, restoring any removed
    /// board payloads so undo of `remove_board` succeeds cleanly.
    pub fn undo(&mut self) -> Result<Option<String>, String> {
        let Some(prev) = self.undo_stack.last().cloned() else {
            return Ok(None);
        };
        let (base_dir, candidate_projects, current_spec) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let target_ids: BTreeSet<&str> =
                prev.spec.boards.iter().map(|b| b.id.as_str()).collect();
            let mut projects = loaded.projects.clone();
            projects.retain(|id, _| target_ids.contains(id.as_str()));
            for (id, payload) in &prev.restored_boards {
                projects.insert(id.clone(), payload.project.clone());
            }
            (
                loaded
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                projects,
                loaded.spec.clone(),
            )
        };
        let (resolved, report, unified_bom) = match self.solve_spec_with_projects(
            &prev.spec,
            &candidate_projects,
            base_dir.as_deref(),
        ) {
            Ok(solved) => solved,
            Err(err) => {
                self.error = Some(err.clone());
                return Err(err);
            }
        };
        let Some(prev) = self.undo_stack.pop() else {
            return Ok(None);
        };
        let Some(loaded_mut) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        let target_ids: BTreeSet<String> = prev.spec.boards.iter().map(|b| b.id.clone()).collect();
        let mut redo_restored_boards = BTreeMap::new();
        for board in &current_spec.boards {
            if !target_ids.contains(&board.id)
                && let Some(project) = loaded_mut.projects.remove(&board.id)
            {
                let drafts = loaded_mut.drafts.remove(&board.id).unwrap_or_default();
                let revision = loaded_mut.board_revisions.remove(&board.id);
                let status = loaded_mut.board_statuses.remove(&board.id);
                redo_restored_boards.insert(
                    board.id.clone(),
                    BoardUndoPayload {
                        project,
                        drafts,
                        revision,
                        status,
                    },
                );
            }
        }
        for (id, payload) in prev.restored_boards {
            loaded_mut.projects.insert(id.clone(), payload.project);
            loaded_mut.drafts.insert(id.clone(), payload.drafts);
            if let Some(rev) = payload.revision {
                loaded_mut.board_revisions.insert(id.clone(), rev);
            }
            if let Some(st) = payload.status {
                loaded_mut.board_statuses.insert(id, st);
            }
        }
        loaded_mut.spec = prev.spec;
        loaded_mut.resolved = resolved;
        loaded_mut.report = report;
        loaded_mut.unified_bom = unified_bom;
        loaded_mut.solve_error = None;
        self.redo_stack.push(AssemblyUndoEntry {
            label: prev.label.clone(),
            spec: current_spec,
            restored_boards: redo_restored_boards,
        });
        self.panel_plan = None;
        self.mate_editor = None;
        self.ic_editor = None;
        self.error = None;
        self.status_note = Some(format!("Undid {}", prev.label));
        self.mark_mutated();
        Ok(Some(prev.label))
    }

    /// Redo the most recently undone assembly edit transactionally: solves the
    /// candidate snapshot BEFORE popping `redo_stack`.
    pub fn redo(&mut self) -> Result<Option<String>, String> {
        let Some(next) = self.redo_stack.last().cloned() else {
            return Ok(None);
        };
        let (base_dir, candidate_projects, current_spec) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let target_ids: BTreeSet<&str> =
                next.spec.boards.iter().map(|b| b.id.as_str()).collect();
            let mut projects = loaded.projects.clone();
            projects.retain(|id, _| target_ids.contains(id.as_str()));
            for (id, payload) in &next.restored_boards {
                projects.insert(id.clone(), payload.project.clone());
            }
            (
                loaded
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                projects,
                loaded.spec.clone(),
            )
        };
        let (resolved, report, unified_bom) = match self.solve_spec_with_projects(
            &next.spec,
            &candidate_projects,
            base_dir.as_deref(),
        ) {
            Ok(solved) => solved,
            Err(err) => {
                self.error = Some(err.clone());
                return Err(err);
            }
        };
        let Some(next) = self.redo_stack.pop() else {
            return Ok(None);
        };
        let Some(loaded_mut) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        let target_ids: BTreeSet<String> = next.spec.boards.iter().map(|b| b.id.clone()).collect();
        let mut undo_restored_boards = BTreeMap::new();
        for board in &current_spec.boards {
            if !target_ids.contains(&board.id)
                && let Some(project) = loaded_mut.projects.remove(&board.id)
            {
                let drafts = loaded_mut.drafts.remove(&board.id).unwrap_or_default();
                let revision = loaded_mut.board_revisions.remove(&board.id);
                let status = loaded_mut.board_statuses.remove(&board.id);
                undo_restored_boards.insert(
                    board.id.clone(),
                    BoardUndoPayload {
                        project,
                        drafts,
                        revision,
                        status,
                    },
                );
            }
        }
        for (id, payload) in next.restored_boards {
            loaded_mut.projects.insert(id.clone(), payload.project);
            loaded_mut.drafts.insert(id.clone(), payload.drafts);
            if let Some(rev) = payload.revision {
                loaded_mut.board_revisions.insert(id.clone(), rev);
            }
            if let Some(st) = payload.status {
                loaded_mut.board_statuses.insert(id, st);
            }
        }
        loaded_mut.spec = next.spec;
        loaded_mut.resolved = resolved;
        loaded_mut.report = report;
        loaded_mut.unified_bom = unified_bom;
        loaded_mut.solve_error = None;
        self.undo_stack.push(AssemblyUndoEntry {
            label: next.label.clone(),
            spec: current_spec,
            restored_boards: undo_restored_boards,
        });
        self.panel_plan = None;
        self.mate_editor = None;
        self.ic_editor = None;
        self.error = None;
        self.status_note = Some(format!("Redid {}", next.label));
        self.mark_mutated();
        Ok(Some(next.label))
    }

    /// Commit any pending edits to a workspace-backed assembly into
    /// `ProjectWorkspace::assemblies` and `ProjectWorkspace::extra_entries`,
    /// bumping `workspace.generation` and marking `workspace.structure_dirty`.
    pub(crate) fn commit_to_workspace(
        &mut self,
        workspace: &mut crate::app::workspace::ProjectWorkspace,
        active_engine: &sparksmith_core::Engine,
        document_epoch: u64,
    ) -> Result<bool, String> {
        if !self.pending_workspace_commit {
            return Ok(false);
        }
        let Some(loaded) = self.loaded.as_ref() else {
            self.pending_workspace_commit = false;
            return Ok(false);
        };
        if loaded.path.is_some() {
            self.pending_workspace_commit = false;
            return Ok(false);
        }

        let json = serde_json::to_vec_pretty(&loaded.spec)
            .map_err(|e| format!("Could not serialize workspace assembly: {e}"))?;

        let target_path = if let Some(active_id) = self.active_assembly_id.clone()
            && let Some(entry) = workspace.assemblies.iter_mut().find(|a| a.id == active_id)
        {
            entry.name = loaded.spec.name.clone();
            entry.path.clone()
        } else {
            let base_id = self
                .active_assembly_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| {
                    let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
                    if stem.is_empty() {
                        "assembly".to_owned()
                    } else {
                        stem
                    }
                });
            let mut candidate = base_id.clone();
            let mut suffix = 2usize;
            while workspace.assemblies.iter().any(|a| a.id == candidate) {
                candidate = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            let path = format!("assemblies/{candidate}.sparksmith-asm.json");
            workspace
                .assemblies
                .push(sparksmith_core::format::AssemblyManifestEntry {
                    id: candidate.clone(),
                    name: loaded.spec.name.clone(),
                    path: path.clone(),
                });
            self.active_assembly_id = Some(candidate);
            path
        };

        workspace.extra_entries.insert(
            target_path,
            sparksmith_core::format::PreservedEntry::Text(Arc::from(json)),
        );
        workspace.structure_dirty = true;
        workspace.generation = workspace.generation.saturating_add(1);
        self.pending_workspace_commit = false;
        self.workspace_synced_key = Some((
            document_epoch,
            workspace.generation,
            active_engine.revision(),
            self.active_assembly_id.clone(),
        ));
        Ok(true)
    }

    /// Create a brand-new empty Layout B assembly workspace ready for adding boards.
    pub fn new_assembly(&mut self, name: impl Into<String>) {
        let name = name.into();
        let spec = AssemblySpec::new(name, Vec::new());
        self.loaded = Some(LoadedAssembly {
            path: None,
            dirty: true,
            spec,
            projects: BTreeMap::new(),
            drafts: BTreeMap::new(),
            board_revisions: BTreeMap::new(),
            board_statuses: BTreeMap::new(),
            solve_error: None,
            resolved: empty_resolved_assembly(),
            report: empty_check_report(),
            unified_bom: empty_unified_bom(),
        });
        self.active_assembly_id = None;
        self.workspace_synced_key = None;
        self.pending_workspace_commit = false;
        self.container_mechanical_entries.clear();
        self.container_mechanical_manifest.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.path_input.clear();
        self.panel_plan = None;
        self.mate_editor = None;
        self.ic_editor = None;
        self.error = None;
        self.status_note =
            Some("Created new assembly — add one or more .sparksmith boards.".into());
        self.written_files.clear();
    }

    /// Load a Layout B `.sparksmith-asm.json` manifest and all referenced child boards,
    /// solving 3D mates, Cross-Board ERC, 3D collisions, and unified BOM.
    pub fn load_manifest(&mut self, asm_path: PathBuf) -> Result<(), String> {
        let loaded = load_assembly(&asm_path)?;
        self.path_input = asm_path.display().to_string();
        if self.export_dir_input.trim().is_empty()
            && let Some(parent) = asm_path.parent()
        {
            self.export_dir_input = parent.join("assembly-out").display().to_string();
        }
        self.active_assembly_id = None;
        self.workspace_synced_key = None;
        self.pending_workspace_commit = false;
        self.container_mechanical_entries.clear();
        self.container_mechanical_manifest.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.loaded = Some(loaded);
        self.panel_plan = None;
        self.mate_editor = None;
        self.ic_editor = None;
        self.error = None;
        self.status_note = Some(format!("Loaded {}", asm_path.display()));
        self.written_files.clear();
        Ok(())
    }

    /// Atomically save the current Layout B assembly manifest to `target` (or its current path).
    pub fn save_manifest(&mut self, target: Option<PathBuf>) -> Result<PathBuf, String> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("Create or open an assembly first".into());
        };
        loaded.spec.validate()?;
        let dest = target
            .or_else(|| loaded.path.clone())
            .ok_or_else(|| "Choose a destination path with Save As… first".to_owned())?;
        let json = serde_json::to_vec_pretty(&loaded.spec)
            .map_err(|e| format!("Could not serialize assembly manifest: {e}"))?;
        sparksmith_io::persistence::atomic_write(&dest, &json)
            .map_err(|e| format!("Could not save '{}': {e}", dest.display()))?;
        loaded.path = Some(dest.clone());
        loaded.dirty = false;
        self.path_input = dest.display().to_string();
        if self.export_dir_input.trim().is_empty()
            && let Some(parent) = dest.parent()
        {
            self.export_dir_input = parent.join("assembly-out").display().to_string();
        }
        self.error = None;
        self.status_note = Some(format!("Saved {}", dest.display()));
        Ok(dest)
    }

    /// Add an external `.sparksmith` board to the loaded assembly transactionally and live re-solve.
    pub fn add_board_from_path(&mut self, board_path: PathBuf) -> Result<String, String> {
        if self.loaded.is_none() {
            self.new_assembly("new-assembly");
        }
        let editor_file = sparksmith_io::persistence::read_project(&board_path)
            .map_err(|e| format!("Could not open '{}': {e}", board_path.display()))?;
        let (id, prev_spec, cmd_result, candidate_projects, base_dir) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let mut idx = loaded.spec.boards.len() + 1;
            let id = loop {
                let candidate = format!("board-{idx}");
                if !loaded.spec.boards.iter().any(|b| b.id == candidate) {
                    break candidate;
                }
                idx += 1;
            };
            let prefix = format!("B{idx}");
            let title = if !editor_file.project.name.trim().is_empty()
                && editor_file.project.name != sparksmith_core::UNTITLED
            {
                Some(editor_file.project.name.clone())
            } else {
                board_path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            };
            let stored_path = loaded
                .path
                .as_deref()
                .and_then(Path::parent)
                .and_then(|base| board_path.strip_prefix(base).ok())
                .map(|rel| rel.display().to_string())
                .unwrap_or_else(|| board_path.display().to_string());

            // Offset each added board along X so newly added boards do not collide at the origin.
            let offset_x_mm = loaded
                .resolved
                .boards
                .values()
                .map(|b| b.substrate_aabb.max[0])
                .fold(0.0_f64, f64::max);
            let origin_x_nm = if loaded.spec.boards.is_empty() {
                Nm::ZERO
            } else {
                Nm::from_mm_f64_rounded(offset_x_mm + 20.0).unwrap_or(Nm::ZERO)
            };

            let entry = BoardEntry {
                id: id.clone(),
                title,
                prefix: Some(prefix),
                board_id: None,
                project_path: Some(stored_path),
                grounded: true,
                initial_pose: TransformSpec::new(
                    [origin_x_nm, Nm::ZERO, Nm::ZERO],
                    [Angle::ZERO; 3],
                ),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            };
            let cmd_result =
                apply_command(&loaded.spec, AssemblyCommand::AddBoard { entry }, None)?;
            let mut candidate_projects = loaded.projects.clone();
            candidate_projects.insert(id.clone(), editor_file.project.clone());
            let base_dir = loaded
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            (
                id,
                loaded.spec.clone(),
                cmd_result,
                candidate_projects,
                base_dir,
            )
        };

        let (resolved, report, unified_bom) = self.solve_spec_with_projects(
            &cmd_result.spec,
            &candidate_projects,
            base_dir.as_deref(),
        )?;
        let rev_hash = hash_project_revision(&editor_file.project);
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        loaded.spec = cmd_result.spec;
        loaded.projects.insert(id.clone(), editor_file.project);
        loaded.drafts.insert(id.clone(), editor_file.drafts);
        loaded.board_revisions.insert(id.clone(), rev_hash.clone());
        loaded.board_statuses.insert(
            id.clone(),
            BoardReferenceStatus::Current {
                revision_hash: rev_hash,
            },
        );
        loaded.resolved = resolved;
        loaded.report = report;
        loaded.unified_bom = unified_bom;
        loaded.solve_error = None;
        loaded.dirty = true;
        self.push_undo_entry(AssemblyUndoEntry {
            label: format!("add board '{id}'"),
            spec: prev_spec,
            restored_boards: BTreeMap::new(),
        });
        self.mark_mutated();
        self.panel_plan = None;
        self.error = None;
        self.status_note = Some(format!("Added board '{id}'"));
        Ok(id)
    }

    /// Remove a board by ID (pruning dangling mates/interconnects) transactionally
    /// and store its full board payload in the undo entry so `undo()` restores it cleanly.
    pub fn remove_board(&mut self, board_id: &str) -> Result<(), String> {
        let (prev_spec, cmd_result, candidate_projects, base_dir) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let cmd_result = apply_command(
                &loaded.spec,
                AssemblyCommand::RemoveBoard {
                    board_id: board_id.to_owned(),
                },
                None,
            )?;
            let mut candidate_projects = loaded.projects.clone();
            candidate_projects.remove(board_id);
            let base_dir = loaded
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            (
                loaded.spec.clone(),
                cmd_result,
                candidate_projects,
                base_dir,
            )
        };
        let (resolved, report, unified_bom) = self.solve_spec_with_projects(
            &cmd_result.spec,
            &candidate_projects,
            base_dir.as_deref(),
        )?;
        let mut restored_boards = BTreeMap::new();
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        if let Some(project) = loaded.projects.remove(board_id) {
            let drafts = loaded.drafts.remove(board_id).unwrap_or_default();
            let revision = loaded.board_revisions.remove(board_id);
            let status = loaded.board_statuses.remove(board_id);
            restored_boards.insert(
                board_id.to_owned(),
                BoardUndoPayload {
                    project,
                    drafts,
                    revision,
                    status,
                },
            );
        } else {
            loaded.drafts.remove(board_id);
            loaded.board_revisions.remove(board_id);
            loaded.board_statuses.remove(board_id);
        }
        loaded.spec = cmd_result.spec;
        loaded.resolved = resolved;
        loaded.report = report;
        loaded.unified_bom = unified_bom;
        loaded.solve_error = None;
        loaded.dirty = true;
        if self
            .mate_editor
            .as_ref()
            .is_some_and(|m| m.board_id == board_id)
        {
            self.mate_editor = None;
        }
        self.push_undo_entry(AssemblyUndoEntry {
            label: format!("remove board '{board_id}'"),
            spec: prev_spec,
            restored_boards,
        });
        self.mark_mutated();
        self.panel_plan = None;
        self.error = None;
        self.status_note = Some(format!("Removed board '{board_id}'"));
        Ok(())
    }

    /// Apply an explicit grounded pose (`TransformSpec`) to `board_id`, validating
    /// and live re-solving via [`SolidCraftAssemblySolver`].
    pub fn apply_board_pose(
        &mut self,
        board_id: &str,
        grounded: bool,
        pose: TransformSpec,
    ) -> Result<(), String> {
        self.apply_board_pose_inner(board_id, grounded, pose, true)
    }

    fn apply_board_pose_inner(
        &mut self,
        board_id: &str,
        grounded: bool,
        pose: TransformSpec,
        record_undo: bool,
    ) -> Result<(), String> {
        self.apply_assembly_command(
            AssemblyCommand::SetBoardPose {
                board_id: board_id.to_owned(),
                grounded,
                pose,
            },
            record_undo.then(|| format!("pose edit on '{board_id}'")),
            true,
        )?;
        self.status_note = Some(format!("Updated pose for '{board_id}'"));
        Ok(())
    }

    /// Add an [`AssemblyMate`] positioning `child_board_id` (marking it ungrounded)
    /// and live re-solve via [`SolidCraftAssemblySolver`].
    pub fn add_board_mate(
        &mut self,
        child_board_id: &str,
        mate: AssemblyMate,
    ) -> Result<(), String> {
        let mate_id = mate.id.clone();
        self.apply_assembly_command(
            AssemblyCommand::AddOrUpdateMate {
                id: Some(mate.id),
                replace_existing: false,
                port_a: mate.port_a,
                port_b: mate.port_b,
                kind: mate.kind,
                clocking_mdeg: mate.clocking_mdeg,
                offset_nm: mate.offset_nm,
                suppressed: mate.suppressed,
                unground_bodies: vec![(child_board_id.to_owned(), false)],
                check_compatibility: false,
            },
            Some(format!("add mate '{mate_id}'")),
            true,
        )?;
        self.status_note = Some(format!("Added mate '{mate_id}' for '{child_board_id}'"));
        Ok(())
    }

    /// Explicitly detach a parametrically mated board into a grounded explicit pose
    /// while preserving its exact resolved 3D transform (both position AND rotation!).
    pub fn detach_board_mate(&mut self, board_id: &str) -> Result<(), String> {
        let pose = {
            let Some(loaded) = &self.loaded else {
                return Err("No active assembly".into());
            };
            let _entry = loaded
                .spec
                .board(board_id)
                .ok_or_else(|| format!("Board '{board_id}' not found"))?;
            if !board_is_mated(&loaded.spec, board_id) {
                self.status_note = Some(format!(
                    "Board '{board_id}' already uses a grounded explicit pose."
                ));
                return Ok(());
            }
            let rb = loaded.resolved.boards.get(board_id).ok_or_else(|| {
                format!("Board '{board_id}' transform is unresolved; cannot detach mate.")
            })?;
            let origin_mm = rb.transform.translation;
            let rot_deg = transform3_to_intrinsic_xyz_deg(&rb.transform);
            TransformSpec::new(
                [
                    Nm::from_mm_f64_rounded(origin_mm[0]).map_err(|e| e.to_string())?,
                    Nm::from_mm_f64_rounded(origin_mm[1]).map_err(|e| e.to_string())?,
                    Nm::from_mm_f64_rounded(origin_mm[2]).map_err(|e| e.to_string())?,
                ],
                [
                    Angle::from_degrees_f64_rounded(rot_deg[0]).map_err(|e| e.to_string())?,
                    Angle::from_degrees_f64_rounded(rot_deg[1]).map_err(|e| e.to_string())?,
                    Angle::from_degrees_f64_rounded(rot_deg[2]).map_err(|e| e.to_string())?,
                ],
            )
        };
        self.apply_assembly_command(
            AssemblyCommand::DetachBoardMates {
                board_id: board_id.to_owned(),
                pose,
            },
            Some(format!("detach mate on '{board_id}'")),
            true,
        )?;
        self.status_note = Some(format!(
            "Detached mate for '{board_id}' (preserved resolved 3D transform)."
        ));
        Ok(())
    }

    /// Add or update an [`AssemblyConnection`] in the loaded assembly and live re-solve.
    pub fn upsert_connection(
        &mut self,
        editing_id: Option<&str>,
        connection: AssemblyConnection,
    ) -> Result<(), String> {
        let ic_id = connection.id().to_owned();
        self.apply_assembly_command(
            AssemblyCommand::UpsertConnection {
                editing_id: editing_id.map(str::to_owned),
                replace_existing: editing_id.is_some(),
                connection,
            },
            Some(format!("connection '{ic_id}'")),
            false,
        )?;
        self.status_note = Some(format!("Saved connection '{ic_id}'"));
        Ok(())
    }

    /// Delete a connection by ID transactionally and live re-solve.
    pub fn remove_connection(&mut self, id: &str) -> Result<(), String> {
        self.apply_assembly_command(
            AssemblyCommand::RemoveConnection { id: id.to_owned() },
            Some(format!("remove connection '{id}'")),
            false,
        )?;
        self.status_note = Some(format!("Removed connection '{id}'"));
        Ok(())
    }

    /// Add a first-class cross-board [`NetBridge`] and immediately re-run ERC.
    pub fn add_net_bridge(&mut self, mut bridge: NetBridge) -> Result<String, String> {
        let Some(loaded) = self.loaded.as_ref() else {
            return Err("No active assembly".into());
        };
        if bridge.id.trim().is_empty() {
            bridge.id = next_unique_bridge_id(&loaded.spec, &bridge.net_a, &bridge.net_b);
        }
        let bridge_id = bridge.id.clone();
        self.apply_assembly_command(
            AssemblyCommand::AddOrUpdateNetBridge {
                id: Some(bridge.id),
                replace_existing: false,
                connection_id: bridge.connection_id,
                board_a: bridge.board_a,
                net_a: bridge.net_a,
                board_b: bridge.board_b,
                net_b: bridge.net_b,
                purpose: bridge.purpose,
                note: bridge.note,
            },
            Some(format!("add net bridge '{bridge_id}'")),
            false,
        )?;
        self.status_note = Some(format!("Added Net Bridge '{bridge_id}'"));
        Ok(bridge_id)
    }

    /// Update the [`NetBridgePurpose`] of an existing [`NetBridge`] transactionally.
    pub fn set_net_bridge_purpose(
        &mut self,
        id: &str,
        purpose: NetBridgePurpose,
    ) -> Result<(), String> {
        self.apply_assembly_command(
            AssemblyCommand::SetNetBridgePurpose {
                id: id.to_owned(),
                purpose,
            },
            Some(format!("update net bridge '{id}'")),
            false,
        )?;
        self.status_note = Some(format!("Updated Net Bridge '{id}'"));
        Ok(())
    }

    /// Delete a cross-board [`NetBridge`] by ID transactionally and re-run ERC.
    pub fn remove_net_bridge(&mut self, id: &str) -> Result<(), String> {
        self.apply_assembly_command(
            AssemblyCommand::RemoveNetBridge { id: id.to_owned() },
            Some(format!("remove net bridge '{id}'")),
            false,
        )?;
        self.status_note = Some(format!("Removed Net Bridge '{id}'"));
        Ok(())
    }

    /// One-click quick-fix (Decision D2): approve an `assembly.net_name_mismatch`
    /// ERC finding as a first-class [`NetBridge`], re-solve, and clear the warning!
    pub fn approve_net_name_mismatch(
        &mut self,
        finding: &AssemblyFinding,
        purpose: Option<NetBridgePurpose>,
    ) -> Result<String, String> {
        let parsed = parse_net_name_mismatch_finding(finding).ok_or_else(|| {
            "Finding is not an actionable assembly.net_name_mismatch warning".to_owned()
        })?;
        let inferred_purpose = purpose.unwrap_or_else(|| {
            match (
                classify_net_name(&parsed.net_a),
                classify_net_name(&parsed.net_b),
            ) {
                (NetDomain::Ground, NetDomain::Ground) => NetBridgePurpose::StarGround,
                (
                    NetDomain::PowerMv(_) | NetDomain::PowerNamed(_),
                    NetDomain::PowerMv(_) | NetDomain::PowerNamed(_),
                ) => NetBridgePurpose::SupplyJoin,
                _ => NetBridgePurpose::SignalAlias,
            }
        });
        let bridge = NetBridge {
            id: String::new(),
            connection_id: parsed.connection_id,
            board_a: parsed.board_a,
            net_a: parsed.net_a,
            board_b: parsed.board_b,
            net_b: parsed.net_b,
            purpose: inferred_purpose,
            note: Some("Approved from assembly.net_name_mismatch quick-fix".into()),
        };
        self.add_net_bridge(bridge)
    }

    /// Add a mechanical [`AssemblyMate`] between two compatible [`PortRef`]s.
    pub fn add_port_mate(
        &mut self,
        port_a: PortRef,
        port_b: PortRef,
        kind: MateKind,
    ) -> Result<String, String> {
        let result = self.apply_assembly_command(
            AssemblyCommand::AddOrUpdateMate {
                id: None,
                replace_existing: false,
                port_a,
                port_b,
                kind,
                clocking_mdeg: Angle::ZERO,
                offset_nm: Nm::ZERO,
                suppressed: false,
                unground_bodies: Vec::new(),
                check_compatibility: true,
            },
            Some("mate".into()),
            false,
        )?;
        let mate_id = result.target_id;
        if let Some(last) = self.undo_stack.last_mut() {
            last.label = format!("mate '{mate_id}'");
        }
        self.status_note = Some(format!("Added mate '{mate_id}'"));
        Ok(mate_id)
    }

    /// Create an electrical [`AssemblyConnection`] (`FlexInterconnect`, `DirectMate`,
    /// or `CableHarness`) between two compatible [`PortRef`]s based on their interfaces.
    pub fn add_port_connection(
        &mut self,
        port_a: PortRef,
        port_b: PortRef,
    ) -> Result<String, String> {
        let (iface_a, pin_count) = {
            let Some(loaded) = &self.loaded else {
                return Err("No active assembly".into());
            };
            let refs: BTreeMap<String, &Project> = loaded
                .projects
                .iter()
                .map(|(k, v)| (k.clone(), v))
                .collect();
            let ra = loaded.resolved.resolve_port(&port_a, &refs)?;
            let rb = loaded.resolved.resolve_port(&port_b, &refs)?;
            let (compatible, issues) = best_port_compatibility(&ra.local, &rb.local);
            if !compatible {
                let reasons: Vec<String> = issues.into_iter().map(|i| i.message).collect();
                return Err(if reasons.is_empty() {
                    "Selected ports are not compatible".into()
                } else {
                    reasons.join("; ")
                });
            }
            (ra.local.interface.clone(), ra.local.contacts.len().max(1))
        };

        let next_id = |prefix: &str| {
            self.loaded.as_ref().map_or_else(
                || format!("{prefix}1"),
                |l| l.spec.next_connection_id(prefix),
            )
        };

        let conn = match iface_a {
            sparksmith_core::library::port::PortInterface::FfcFpc { .. } => {
                let id = next_id("ffc");
                AssemblyConnection::FlexInterconnect {
                    id,
                    port_a,
                    port_b,
                    cable_type: FfcCableType::SameSideTypeA,
                    thickness_nm: Nm::try_new(300_000).unwrap_or(Nm::ZERO),
                    min_bend_radius_nm: Nm::try_new(2_000_000).unwrap_or(Nm::ZERO),
                    nominal_length_nm: None,
                    slack_nm: Nm::try_new(8_000_000).unwrap_or(Nm::ZERO),
                    waypoints_nm: Vec::new(),
                    part_number: None,
                    expect_pin1_to_pin1: true,
                    isolated: false,
                }
            }
            sparksmith_core::library::port::PortInterface::PinHeader { .. }
            | sparksmith_core::library::port::PortInterface::Mezzanine { .. } => {
                let id = next_id("b2b");
                AssemblyConnection::DirectMate {
                    id,
                    port_a,
                    port_b,
                    pin_map: PinMapMode::AutoFromGeometry,
                    isolated: false,
                }
            }
            _ => {
                let id = next_id("harness");
                let mut wires = Vec::with_capacity(pin_count);
                for pin in 1..=pin_count {
                    wires.push(HarnessWire {
                        wire_id: format!("W{pin}"),
                        from_port: port_a.clone(),
                        from_pin: pin.to_string(),
                        to_port: port_b.clone(),
                        to_pin: pin.to_string(),
                        awg: 26,
                        color: "GRY".into(),
                        signal_hint: None,
                        waypoints_override_nm: None,
                        conductor_kind: ConductorKind::DiscreteWire,
                    });
                }
                AssemblyConnection::CableHarness {
                    id: id.clone(),
                    name: id,
                    wires,
                    waypoints_nm: Vec::new(),
                    extra_termination_length_nm: Nm::try_new(10_000_000).unwrap_or(Nm::ZERO),
                    sleeve: None,
                    isolated: false,
                }
            }
        };
        let conn_id = conn.id().to_owned();
        self.upsert_connection(None, conn)?;
        Ok(conn_id)
    }

    /// Select (or clear) the active highlighted cross-board net in the 3D viewport.
    pub fn select_cross_board_net(&mut self, idx: Option<usize>, clicked_pick_id: Option<u64>) {
        self.selected_cross_net_idx = idx;
        self.selected_net_pick_id = clicked_pick_id;
        if idx.is_none() {
            self.follow_net_xray = false;
        }
    }

    /// Export unified BOM (`unified-bom.csv`) and wire harness cut-list
    /// (`harness-cut-list.csv`) into `out_dir`.
    /// Refuses fail-closed if any board is missing/stale or if solving failed
    /// (never emits an empty BOM or overwrites valid outputs on error).
    pub fn export_unified_bom(&mut self, out_dir: &Path) -> Result<Vec<String>, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
        loaded.check_release_ready()?;
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("Could not create '{}': {e}", out_dir.display()))?;
        let mut written = Vec::new();
        let bom_path = out_dir.join("unified-bom.csv");
        sparksmith_io::persistence::atomic_write(
            &bom_path,
            bom::unified_bom_csv(&loaded.unified_bom).as_bytes(),
        )
        .map_err(|e| format!("Could not write '{}': {e}", bom_path.display()))?;
        written.push(bom_path.display().to_string());

        if !loaded.unified_bom.harness_wires.is_empty() {
            let cut_path = out_dir.join("harness-cut-list.csv");
            sparksmith_io::persistence::atomic_write(
                &cut_path,
                bom::harness_cut_list_csv(&loaded.unified_bom).as_bytes(),
            )
            .map_err(|e| format!("Could not write '{}': {e}", cut_path.display()))?;
            written.push(cut_path.display().to_string());
        }
        self.written_files = written.clone();
        self.error = None;
        Ok(written)
    }

    /// Whether the stored [`MixedPanelPlan`] no longer matches the current
    /// assembly boards, counts, or depanelization preference (`M2`).
    pub fn panel_plan_is_stale(&self) -> bool {
        let (Some(loaded), Some(plan)) = (&self.loaded, &self.panel_plan) else {
            return false;
        };
        if loaded.check_release_ready().is_err() {
            return true;
        }
        let Ok((boards, request)) = build_assembly_panel_inputs(loaded, self.panel_prefer) else {
            return true;
        };
        let Ok(actual) = mixed_panel_input_fingerprint(&boards, &request) else {
            return true;
        };
        actual != plan.input_fingerprint
    }

    /// Suggest (preview) a revision-bound [`MixedPanelPlan`] combining every
    /// board in the loaded assembly via [`plan_mixed_panel`].
    pub fn preview_mixed_panel(&mut self) -> Result<&MixedPanelPlan, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
        loaded.check_release_ready()?;
        let (boards, req) = build_assembly_panel_inputs(loaded, self.panel_prefer)?;
        let plan = plan_mixed_panel(&boards, &req).map_err(|e| format!("{e}"))?;
        self.panel_plan = Some(plan);
        self.error = None;
        self.panel_plan
            .as_ref()
            .ok_or_else(|| "Panel preview unavailable".into())
    }

    /// Atomically stage, preflight-check, readback-verify, and publish the
    /// assembly mixed-board panel via [`export_mixed_panel_staged`] (`M2`).
    pub fn export_mixed_panel(&mut self, out_dir: &Path) -> Result<Vec<String>, String> {
        if let Some(loaded) = &self.loaded {
            loaded.check_release_ready()?;
        } else {
            return Err("Open or create an assembly first".into());
        }
        if self.panel_plan_is_stale() {
            return Err(
                "Mixed-panel inputs or depanelization preference changed; click Preview Mixed Panel again before exporting."
                    .into(),
            );
        }
        if self.panel_plan.is_none() {
            self.preview_mixed_panel()?;
        }
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
        loaded.check_release_ready()?;
        let Some(plan) = &self.panel_plan else {
            return Err("Run Preview Mixed Panel first".into());
        };
        let (boards, _req) = build_assembly_panel_inputs(loaded, self.panel_prefer)?;
        let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
        let opts = FabricationOptions {
            base_name: Some(stem.clone()),
            outputs: Outputs {
                odb: self.panel_include_odb,
                ..sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs()
            },
            ..FabricationOptions::default()
        };
        let panel_dir = out_dir.join(format!("{stem}-mixed-panel"));
        let req = MixedPanelExportRequest {
            output: panel_dir.clone(),
            zip: false,
            stem,
            profile: None,
            options: opts,
            boards: &boards,
            plan,
        };
        let result = export_mixed_panel_staged(&req, &CheckSettings::default(), &mut |_| {
            ControlFlow::Continue(())
        })
        .map_err(|e| format!("{e}"))?;
        let written: Vec<String> = result
            .report
            .files
            .iter()
            .map(|f| panel_dir.join(&f.name).display().to_string())
            .collect();
        self.written_files = written.clone();
        self.error = None;
        Ok(written)
    }

    /// Export the complete multi-board 3D assembly (boards + flex folds +
    /// interconnects + stiffeners) as a Studio PBR binary glTF 2.0 (`.glb`)
    /// via [`export_assembly_glb`].
    pub fn export_assembly_glb_to(&mut self, out_dir: &Path) -> Result<PathBuf, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
        loaded.check_release_ready()?;
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("Could not create '{}': {e}", out_dir.display()))?;
        let scene = build_assembly_glb_scene(loaded)?;
        let bytes =
            export_assembly_glb(&scene).map_err(|e| format!("Assembly .glb export: {e}"))?;
        let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
        let glb_path = out_dir.join(format!("{stem}-assembly.glb"));
        sparksmith_io::persistence::atomic_write(&glb_path, &bytes)
            .map_err(|e| format!("Could not write '{}': {e}", glb_path.display()))?;
        self.written_files = vec![glb_path.display().to_string()];
        self.error = None;
        Ok(glb_path)
    }

    /// Export all wire harnesses in the loaded assembly as native SolidCraft
    /// `CableRoute` + `CableBody` features in a `.sc` file via [`export_wire_harness_sc`].
    pub fn export_wire_harness_sc_to(&mut self, out_dir: &Path) -> Result<PathBuf, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
        loaded.check_release_ready()?;
        let specs = build_wire_harness_sc_specs(loaded)?;
        if specs.is_empty() {
            return Err("This assembly has no wire harnesses to export to .sc".into());
        }
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("Could not create '{}': {e}", out_dir.display()))?;
        let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
        let native = export_wire_harness_sc(&loaded.spec.name, &specs)
            .map_err(|e| format!("Wire harness .sc export: {e}"))?;
        let sc_path = unique_sc_output_path(out_dir, &format!("{stem}-harness"));
        let sc_text = sc_path
            .to_str()
            .ok_or_else(|| "Output path must be valid UTF-8".to_owned())?;
        let writer = |target: &str,
                      write: &mut dyn FnMut(&str) -> sparksmith_solidcraft::Result<()>|
         -> sparksmith_solidcraft::Result<()> {
            let target_path = Path::new(target);
            if target_path.exists() {
                return Err(sparksmith_solidcraft::Error::Invalid(
                    "output exists; choose a new .sc filename".into(),
                ));
            }
            let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let temp = parent.join(format!(
                ".sparksmith-harness-{}-{stamp}.sc",
                std::process::id()
            ));
            let staged = temp.to_str().ok_or_else(|| {
                sparksmith_solidcraft::Error::Invalid("staged path must be UTF-8".into())
            })?;
            if let Err(err) = write(staged) {
                let _ = std::fs::remove_file(&temp);
                return Err(err);
            }
            if target_path.exists() {
                let _ = std::fs::remove_file(&temp);
                return Err(sparksmith_solidcraft::Error::Invalid(
                    "output exists; choose a new .sc filename".into(),
                ));
            }
            std::fs::rename(&temp, target_path).map_err(|e| {
                let _ = std::fs::remove_file(&temp);
                sparksmith_solidcraft::Error::Io(e)
            })?;
            Ok(())
        };
        native
            .save_new(NewFile::new(sc_text, &writer))
            .map_err(|e| format!("Could not save '{}': {e}", sc_path.display()))?;
        self.written_files = vec![sc_path.display().to_string()];
        self.error = None;
        Ok(sc_path)
    }

    fn poll_pickers(&mut self) {
        if let Some(rx) = &self.picking_file {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_file = None;
                    if let Err(e) = self.load_manifest(path) {
                        self.error = Some(e);
                    }
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_file = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.picking_save_as {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_save_as = None;
                    if let Err(e) = self.save_manifest(Some(path)) {
                        self.error = Some(e);
                    }
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_save_as = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.picking_add_board {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_add_board = None;
                    if let Err(e) = self.add_board_from_path(path) {
                        self.error = Some(e);
                    }
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_add_board = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.picking_export_dir {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_export_dir = None;
                    self.export_dir_input = path.display().to_string();
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_export_dir = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn start_pick_manifest(&mut self, ctx: &egui::Context) {
        if self.picking_file.is_some() {
            return;
        }
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Open Multi-Board Assembly (.sparksmith-asm.json)")
            .add_filter("Sparksmith Assembly", &["json"]);
        if let Ok(rx) = crate::file_picker::pick_file(ctx, dialog, "sparksmith-asm-open") {
            self.picking_file = Some(rx);
        }
    }

    fn start_pick_save_as(&mut self, ctx: &egui::Context) {
        if self.picking_save_as.is_some() {
            return;
        }
        let default_name = self
            .loaded
            .as_ref()
            .map(|l| {
                format!(
                    "{}.sparksmith-asm.json",
                    sparksmith_core::fabrication::stem_of(&l.spec.name)
                )
            })
            .unwrap_or_else(|| "assembly.sparksmith-asm.json".into());
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Save Multi-Board Assembly (.sparksmith-asm.json)")
            .set_file_name(default_name)
            .add_filter("Sparksmith Assembly", &["json"]);
        if let Ok(rx) = crate::file_picker::save_file(ctx, dialog, "sparksmith-asm-save") {
            self.picking_save_as = Some(rx);
        }
    }

    fn start_pick_add_board(&mut self, ctx: &egui::Context) {
        if self.picking_add_board.is_some() {
            return;
        }
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Add .sparksmith board to assembly")
            .add_filter("Sparksmith Project", &["sparksmith"]);
        if let Ok(rx) = crate::file_picker::pick_file(ctx, dialog, "sparksmith-asm-add-board") {
            self.picking_add_board = Some(rx);
        }
    }

    fn start_pick_export_dir(&mut self, ctx: &egui::Context) {
        if self.picking_export_dir.is_some() {
            return;
        }
        let dialog = crate::file_picker::dialog(ctx).set_title("Choose assembly output folder");
        if let Ok(rx) = crate::file_picker::pick_folder(ctx, dialog, "sparksmith-asm-outdir") {
            self.picking_export_dir = Some(rx);
        }
    }
}

fn board_is_mated(spec: &AssemblySpec, board_id: &str) -> bool {
    let is_grounded = spec.board(board_id).is_some_and(|b| b.grounded);
    !is_grounded
        && spec.mates.iter().any(|m| {
            !m.suppressed
                && (m.port_a.board_id() == Some(board_id) || m.port_b.board_id() == Some(board_id))
        })
}

fn empty_resolved_assembly() -> ResolvedAssembly {
    ResolvedAssembly::default()
}

fn empty_check_report() -> AssemblyCheckReport {
    AssemblyCheckReport {
        assembly_name: String::new(),
        board_count: 0,
        interconnect_count: 0,
        findings: Vec::new(),
        cross_board_nets: Vec::new(),
        net_graph: CrossBoardNetGraph::default(),
        resolved_interconnects: Vec::new(),
        resolved_ffcs: Vec::new(),
        resolved_harnesses: Vec::new(),
    }
}

fn empty_unified_bom() -> UnifiedAssemblyBom {
    UnifiedAssemblyBom {
        assembly_name: String::new(),
        lines: Vec::new(),
        ffc_ribbons: Vec::new(),
        harness_wires: Vec::new(),
    }
}

/// Decompose a rigid [`Transform3`] rotation matrix into intrinsic X → Y → Z
/// Euler angles in degrees (`[0, 360)`), inverting `Transform3::intrinsic_xyz`
/// (`Rx(a) · Ry(b) · Rz(c)`).
pub(crate) fn transform3_to_intrinsic_xyz_deg(t: &Transform3) -> [f64; 3] {
    let r = &t.rotation;
    let sb = r[0][2].clamp(-1.0, 1.0);
    let b = sb.asin();
    let (a, c) = if sb.abs() < 0.999_999 {
        ((-r[1][2]).atan2(r[2][2]), (-r[0][1]).atan2(r[0][0]))
    } else if sb > 0.0 {
        // Gimbal lock at +90°: sin(a + c) = r[1][0], cos(a + c) = r[1][1]
        (r[1][0].atan2(r[1][1]), 0.0)
    } else {
        // Gimbal lock at -90°: -sin(a - c) = r[1][0], cos(a - c) = r[1][1]
        ((-r[1][0]).atan2(r[1][1]), 0.0)
    };
    let norm = |rad: f64| {
        let deg = rad.to_degrees().rem_euclid(360.0);
        if (deg - 360.0).abs() < 1e-6 || deg.abs() < 1e-9 {
            0.0
        } else {
            deg
        }
    };
    [norm(a), norm(b), norm(c)]
}

/// Load a Layout B `.sparksmith-asm.json` manifest and solve all boards, mates,
/// ERC, 3D collisions, and unified BOM.
pub fn load_assembly(asm_path: &Path) -> Result<LoadedAssembly, String> {
    let bytes = std::fs::read(asm_path)
        .map_err(|e| format!("Cannot read assembly '{}': {e}", asm_path.display()))?;
    let spec: AssemblySpec = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid assembly manifest '{}': {e}", asm_path.display()))?;
    spec.validate()?;

    let base_dir = asm_path.parent().unwrap_or_else(|| Path::new("."));
    let mut projects = BTreeMap::new();
    let mut drafts = BTreeMap::new();
    for entry in &spec.boards {
        let project_path = entry.project_path.as_deref().ok_or_else(|| {
            format!(
                "Board '{}' references container-local board_id without external project_path",
                entry.id
            )
        })?;
        let p = Path::new(project_path);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        let editor_file = sparksmith_io::persistence::read_project(&full).map_err(|e| {
            format!(
                "Cannot load board '{}' from '{}': {e}",
                entry.id,
                full.display()
            )
        })?;
        projects.insert(entry.id.clone(), editor_file.project);
        drafts.insert(entry.id.clone(), editor_file.drafts);
    }

    let mut board_revisions = BTreeMap::new();
    let mut board_statuses = BTreeMap::new();
    for (id, proj) in &projects {
        let rev = hash_project_revision(proj);
        board_revisions.insert(id.clone(), rev.clone());
        board_statuses.insert(
            id.clone(),
            BoardReferenceStatus::Current { revision_hash: rev },
        );
    }

    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let mut cache = MechanicalDesignCache::default();
    let (resolved, report, unified_bom) = solve_assembly_with_options(
        &spec,
        &refs,
        Some(base_dir),
        &BTreeMap::new(),
        &[],
        &mut cache,
        AssemblyCheckOptions::default(),
    )?;

    Ok(LoadedAssembly {
        path: Some(asm_path.to_path_buf()),
        dirty: false,
        spec,
        projects,
        drafts,
        board_revisions,
        board_statuses,
        solve_error: None,
        resolved,
        report,
        unified_bom,
    })
}

fn build_assembly_panel_inputs<'a>(
    loaded: &'a LoadedAssembly,
    prefer: AssemblyPanelPrefer,
) -> Result<(Vec<MixedPanelBoard<'a>>, MixedPanelSuggestRequest), String> {
    if loaded.spec.boards.is_empty() {
        return Err("Add at least one board before panelizing".into());
    }
    let mut boards = Vec::with_capacity(loaded.spec.boards.len());
    for entry in &loaded.spec.boards {
        let project = loaded
            .projects
            .get(&entry.id)
            .ok_or_else(|| format!("Board '{}' is not loaded", entry.id))?;
        let drafts = loaded
            .drafts
            .get(&entry.id)
            .ok_or_else(|| format!("Board '{}' drafts are not loaded", entry.id))?;
        let count = loaded
            .spec
            .panel_defaults
            .as_ref()
            .and_then(|d| d.counts.get(&entry.id).copied())
            .unwrap_or(1)
            .max(1);
        boards.push(MixedPanelBoard {
            id: entry.id.as_str(),
            prefix: entry.effective_prefix(),
            title: entry.title.as_deref(),
            project_path: entry.project_path.as_deref(),
            project,
            drafts,
            count,
        });
    }
    let mut req = MixedPanelSuggestRequest {
        prefer_method: prefer.to_core(),
        ..Default::default()
    };
    if let Some(defaults) = &loaded.spec.panel_defaults {
        req.max_panel_x_nm = defaults.max_panel_x_nm;
        req.max_panel_y_nm = defaults.max_panel_y_nm;
        req.rail_width_nm = defaults.rail_width_nm;
    }
    Ok((boards, req))
}

fn transform3_to_mat4(t: &Transform3) -> [[f64; 4]; 4] {
    [
        [
            t.rotation[0][0],
            t.rotation[0][1],
            t.rotation[0][2],
            t.translation[0],
        ],
        [
            t.rotation[1][0],
            t.rotation[1][1],
            t.rotation[1][2],
            t.translation[1],
        ],
        [
            t.rotation[2][0],
            t.rotation[2][1],
            t.rotation[2][2],
            t.translation[2],
        ],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn material_pbr_params(kind: &AssemblyMaterialKind) -> ([f32; 4], f32, f32, f32, &'static str) {
    match kind {
        AssemblyMaterialKind::KaptonPolyimide => ([0.78, 0.45, 0.08, 1.0], 0.0, 0.32, 0.45, "ffc"),
        AssemblyMaterialKind::CopperTrace => ([0.85, 0.50, 0.28, 1.0], 0.92, 0.25, 0.0, "ffc"),
        AssemblyMaterialKind::GoldContact => ([0.95, 0.78, 0.26, 1.0], 0.96, 0.18, 0.0, "b2b"),
        AssemblyMaterialKind::Stiffener => ([0.20, 0.22, 0.24, 1.0], 0.10, 0.55, 0.0, "stiffener"),
        AssemblyMaterialKind::WireInsulation { color } => {
            let rgba = match color.to_ascii_uppercase().as_str() {
                "RED" => [0.78, 0.12, 0.10, 1.0],
                "BLK" | "BLACK" => [0.10, 0.10, 0.11, 1.0],
                "YEL" | "YELLOW" => [0.88, 0.74, 0.12, 1.0],
                "GRN" | "GREEN" => [0.14, 0.56, 0.22, 1.0],
                "BLU" | "BLUE" => [0.12, 0.34, 0.78, 1.0],
                "WHT" | "WHITE" => [0.90, 0.90, 0.88, 1.0],
                "ORG" | "ORANGE" => [0.88, 0.42, 0.08, 1.0],
                "VIO" | "VIOLET" => [0.46, 0.18, 0.68, 1.0],
                _ => [0.45, 0.48, 0.52, 1.0],
            };
            (rgba, 0.0, 0.48, 0.0, "harness")
        }
        AssemblyMaterialKind::ConnectorBody => ([0.14, 0.14, 0.16, 1.0], 0.0, 0.45, 0.0, "b2b"),
        AssemblyMaterialKind::PinMetal => ([0.88, 0.86, 0.78, 1.0], 0.95, 0.22, 0.0, "b2b"),
    }
}

fn assembly_mesh_to_glb_part(part: &AssemblyMeshPart, idx: usize) -> AssemblyGlbMeshPart {
    let (base_color, metallic, roughness, clearcoat, role) = material_pbr_params(&part.material);
    let positions_mm: Vec<[f32; 3]> = part
        .positions_mm
        .iter()
        .map(|p| [p[0] as f32, p[1] as f32, p[2] as f32])
        .collect();
    let normals: Vec<[f32; 3]> = part
        .normals
        .iter()
        .map(|n| [n[0] as f32, n[1] as f32, n[2] as f32])
        .collect();
    let mut indices = Vec::with_capacity(part.triangles.len() * 3);
    for tri in &part.triangles {
        indices.push(tri[0]);
        indices.push(tri[1]);
        indices.push(tri[2]);
    }
    let id = format!(
        "{}_{idx}",
        sparksmith_core::fabrication::stem_of(&part.name)
    );
    AssemblyGlbMeshPart {
        id,
        label: part.name.clone(),
        kind: "ic".into(),
        role: role.into(),
        default_opacity: 1.0,
        explode_axis_mm: [0.0, 0.0, 1.0],
        explode_distance_mm: 0.0,
        base_color,
        metallic,
        roughness,
        clearcoat,
        positions_mm,
        normals,
        indices,
    }
}

pub(crate) fn build_assembly_glb_scene<'a>(
    loaded: &'a LoadedAssembly,
) -> Result<AssemblyGlbScene<'a>, String> {
    let mut boards = Vec::with_capacity(loaded.spec.boards.len());
    for (idx, entry) in loaded.spec.boards.iter().enumerate() {
        let project = loaded
            .projects
            .get(&entry.id)
            .ok_or_else(|| format!("Board '{}' is not loaded", entry.id))?;
        let rb = loaded
            .resolved
            .boards
            .get(&entry.id)
            .ok_or_else(|| format!("Board '{}' transform is not resolved", entry.id))?;
        let flex_bends: Vec<AssemblyFlexBend> = rb
            .effective_bends
            .iter()
            .map(|b| AssemblyFlexBend {
                axis_origin_mm: [
                    b.axis_origin_nm[0].to_mm_f64(),
                    b.axis_origin_nm[1].to_mm_f64(),
                ],
                axis_dir_deg: b.axis_dir_mdeg.to_degrees_f64(),
                bend_radius_mm: b.bend_radius_nm.to_mm_f64(),
                bend_angle_deg: b.bend_angle_mdeg.to_degrees_f64(),
            })
            .collect();
        boards.push(AssemblyGlbBoard {
            id: entry.id.clone(),
            label: entry.title.clone().unwrap_or_else(|| entry.id.clone()),
            project,
            transform_mm: transform3_to_mat4(&rb.transform),
            explode_axis_mm: [0.0, 0.0, 1.0],
            explode_distance_mm: (idx as f64) * 20.0,
            flex_bends,
        });
    }

    let mesh_parts = collect_assembly_mesh_parts(
        &loaded.spec,
        &loaded.resolved,
        &loaded.report.resolved_interconnects,
    );
    let parts: Vec<AssemblyGlbMeshPart> = mesh_parts
        .iter()
        .enumerate()
        .map(|(i, p)| assembly_mesh_to_glb_part(p, i))
        .collect();

    Ok(AssemblyGlbScene { boards, parts })
}

fn build_wire_harness_sc_specs(loaded: &LoadedAssembly) -> Result<Vec<WireHarnessScSpec>, String> {
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let mut specs = Vec::new();
    for conn in &loaded.spec.connections {
        let AssemblyConnection::CableHarness {
            id,
            name,
            wires,
            waypoints_nm,
            extra_termination_length_nm,
            sleeve,
            ..
        } = conn
        else {
            continue;
        };
        let resolved = ResolvedHarness::resolve(
            CableHarnessInput {
                id,
                name,
                wires,
                waypoints_nm,
                extra_termination_length_nm: *extra_termination_length_nm,
                sleeve: sleeve.as_deref(),
            },
            &loaded.resolved,
            &refs,
        )?;
        let Some(first_wire) = resolved.wires.first() else {
            continue;
        };
        // Bundle diameter estimate from wire count and AWG insulated OD.
        let avg_wire_od_mm: f64 = resolved
            .wires
            .iter()
            .map(|w| awg_insulated_od_mm(w.awg))
            .sum::<f64>()
            / (resolved.wires.len().max(1) as f64);
        let bundle_diameter_mm =
            (avg_wire_od_mm * (resolved.wires.len() as f64).sqrt() * 1.15).max(1.2);
        specs.push(WireHarnessScSpec {
            id: resolved.id,
            label: resolved.name,
            waypoints_mm: first_wire.path_mm.clone(),
            bundle_diameter_mm,
        });
    }
    Ok(specs)
}

fn awg_insulated_od_mm(awg: u8) -> f64 {
    let conductor_mm = 0.127 * 92.0_f64.powf((36.0 - f64::from(awg)) / 39.0);
    (conductor_mm + 0.5).max(0.8)
}

fn unique_sc_output_path(dir: &Path, stem: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.sc"));
    if !first.exists() {
        return first;
    }
    for n in 2..=999 {
        let candidate = dir.join(format!("{stem}-{n}.sc"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-export.sc"))
}

/// Discover placed component designators on `project`, prioritizing connectors (`J*`, `P*`, `CON*`, `X*`, `CN*`).
fn board_connector_designators(project: Option<&Project>) -> Vec<String> {
    let Some(project) = project else {
        return Vec::new();
    };
    let mut preferred = Vec::new();
    let mut others = Vec::new();
    for pl in &project.placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let d = inst.designator.as_str();
        let upper = d.to_ascii_uppercase();
        if upper.starts_with('J')
            || upper.starts_with("CON")
            || upper.starts_with("CN")
            || upper.starts_with('P')
            || upper.starts_with('X')
        {
            preferred.push(d.to_owned());
        } else {
            others.push(d.to_owned());
        }
    }
    preferred.sort();
    preferred.dedup();
    others.sort();
    others.dedup();
    preferred.extend(others);
    preferred
}

/// Discover pin/pad numbers for a placed connector `designator` on `project`.
fn connector_pin_numbers(project: Option<&Project>, designator: &str) -> Vec<String> {
    let Some(project) = project else {
        return Vec::new();
    };
    let Some(inst) = project
        .instances
        .iter()
        .find(|i| i.designator == designator)
    else {
        return Vec::new();
    };
    if let Ok(resolved) = sparksmith_core::instances::resolve(&project.library, inst)
        && let Some(phys) = resolved.physical
    {
        let electrical_terms: std::collections::BTreeSet<_> = resolved
            .component
            .definition
            .terminals
            .iter()
            .filter(|t| t.is_electrical())
            .map(|t| t.id)
            .collect();
        let mut pads: Vec<String> = phys
            .footprint
            .definition
            .pads
            .iter()
            .filter(|p| !p.number.is_empty())
            .filter(|p| {
                p.terminal
                    .and_then(|pkg_term| phys.binding.definition.terminal_of(pkg_term))
                    .is_some_and(|comp_term| electrical_terms.contains(&comp_term))
            })
            .map(|p| p.number.clone())
            .collect();
        pads.dedup();
        if !pads.is_empty() {
            return pads;
        }
    }
    let Some(comp) = project.library.component(inst.component) else {
        return Vec::new();
    };
    let mut pins: Vec<String> = (1..=comp.definition.terminals.len())
        .map(|i| i.to_string())
        .collect();
    pins.dedup();
    pins
}

fn parse_nm_mm(raw: &str, label: &str) -> Result<Nm, String> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a finite number in mm"))?;
    if !v.is_finite() {
        return Err(format!("{label} must be finite"));
    }
    Nm::from_mm_f64_rounded(v).map_err(|e| format!("{label}: {e}"))
}

fn parse_pos_nm_mm(raw: &str, label: &str) -> Result<Nm, String> {
    let nm = parse_nm_mm(raw, label)?;
    if nm.get() <= 0 {
        return Err(format!("{label} must be greater than 0 mm"));
    }
    Ok(nm)
}

fn parse_angle_deg(raw: &str, label: &str) -> Result<Angle, String> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a finite angle in degrees"))?;
    if !v.is_finite() {
        return Err(format!("{label} must be finite"));
    }
    Angle::from_degrees_f64_rounded(v).map_err(|e| format!("{label}: {e}"))
}

/// Render the Multi-Board Assembly Authoring & Inspector window while open.
pub fn assembly_window_ui(ctx: &egui::Context, state: &mut AssemblyInspectorState) {
    if !state.open {
        return;
    }
    state.poll_pickers();
    let closed = ui_kit::Window::new(
        egui::Id::unique("app-multi-board-assembly"),
        "component",
        "Multi-Board Assembly",
    )
    .cards(2.0)
    .show_body(ctx, |ui| {
        if let Some(err) = &state.error {
            kit::refusal_wrapped(ui, err);
        }
        if let Some(note) = &state.status_note {
            kit::note(ui, note);
        }

        kit::row(ui, "Manifest", |ui| {
            kit::text_field(
                ui,
                "assembly-manifest-path",
                &mut state.path_input,
                "Path to .sparksmith-asm.json",
                false,
            );
        });
        let loaded_path = state.loaded.as_ref().and_then(|l| l.path.as_ref());
        let has_loaded = state.loaded.is_some();
        let has_path = loaded_path.is_some();
        let path_differs = !state.path_input.trim().is_empty()
            && loaded_path
                .map(|p| p.display().to_string())
                .as_deref()
                != Some(state.path_input.trim());
        let can_save = state
            .loaded
            .as_ref()
            .is_some_and(|l| !l.spec.boards.is_empty());
        let open_style = if has_loaded {
            Button::Normal
        } else {
            Button::Primary
        };
        // Deduplicated manifest action row (Pass 2 UX P2 #8): no redundant Open/Load/Save/Refresh clutter.
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "New", Button::Normal).clicked() {
                state.new_assembly("new-assembly");
            }
            if ui_kit::button(ui, "Open…", open_style).clicked() {
                state.start_pick_manifest(ctx);
            }
            if path_differs && ui_kit::button(ui, "Load", Button::Normal).clicked() {
                let p = state.path_input.trim().to_owned();
                if let Err(e) = state.load_manifest(PathBuf::from(p)) {
                    state.error = Some(e);
                }
            }
            ui.add_enabled_ui(can_save, |ui| {
                if ui_kit::button(ui, "Save", Button::Normal).clicked() {
                    if has_path {
                        if let Err(e) = state.save_manifest(None) {
                            state.error = Some(e);
                        }
                    } else {
                        state.start_pick_save_as(ctx);
                    }
                }
                if has_path && ui_kit::button(ui, "Save As…", Button::Normal).clicked() {
                    state.start_pick_save_as(ctx);
                }
            });
            if has_loaded {
                if ui_kit::button(ui, "3D Assembly", Button::Primary).clicked() {
                    state.workspace_active = true;
                    state.open = false;
                    state.pending_actions.push(AssemblyUiAction::EnterWorkspace);
                }
                let sync_label = if state.hub_sync_busy {
                    "Syncing…"
                } else {
                    "Sync Hub"
                };
                ui.add_enabled_ui(!state.hub_sync_busy, |ui| {
                    if ui_kit::button(ui, sync_label, Button::Normal).clicked() {
                        state
                            .pending_actions
                            .push(AssemblyUiAction::TriggerHolisticHubSync);
                    }
                });
            }
        });

        let Some(loaded_summary) = state.loaded.as_ref().map(|l| {
            (
                l.spec.boards.len(),
                l.spec.connections.len(),
                l.report.errors().count(),
                l.report.warnings().count(),
                l.report.passed(),
                l.dirty,
                l.missing_or_stale_boards(),
                l.solve_error.clone(),
            )
        }) else {
            kit::note(
                ui,
                "Create a new assembly or open a .sparksmith-asm.json manifest to author 3D board mates, FFC/FPC ribbons, wire harnesses, cross-board ERC & 3D clearance checks, unified BOM, mixed-board panels, and .glb/.sc exports.",
            );
            return;
        };

        let mut meta_changed = false;
        if let Some(loaded) = state.loaded.as_mut() {
            let mut name = loaded.spec.name.clone();
            if kit::text_row(ui, "Assembly name", &mut name).changed() && name != loaded.spec.name {
                loaded.spec.name = name;
                loaded.dirty = true;
                meta_changed = true;
            }
            let mut desc = loaded.spec.description.clone().unwrap_or_default();
            if kit::text_row(ui, "Description", &mut desc).changed() {
                let next = (!desc.trim().is_empty()).then_some(desc);
                if next != loaded.spec.description {
                    loaded.spec.description = next;
                    loaded.dirty = true;
                    meta_changed = true;
                }
            }
        }
        if meta_changed {
            state.mark_mutated();
        }

        let (
            board_count,
            ic_count,
            err_count,
            warn_count,
            passed,
            dirty,
            stale_or_missing,
            solve_error,
        ) = loaded_summary;
        let total_errors =
            err_count + stale_or_missing.len() + usize::from(solve_error.is_some());
        let (pill_level, status_text) = verification_pill_status(
            board_count,
            total_errors,
            warn_count,
            passed && stale_or_missing.is_empty() && solve_error.is_none(),
            dirty,
        );
        // Crisp red error status pill when assembly verification has errors (Pass 2 UX P2 #8).
        kit::row(ui, "Verification", |ui| {
            toast::state_chip(ui, pill_level, &status_text);
        });
        if let Some(err) = &solve_error {
            kit::refusal_wrapped(ui, err);
        }
        for (_, reason) in &stale_or_missing {
            kit::refusal_wrapped(ui, reason);
        }

        // 4 compact tabs on a single stable row.
        ui.horizontal(|ui| {
            let tab_btn =
                |ui: &mut egui::Ui, current: AssemblyTab, target: AssemblyTab, label: &str| {
                    let style = if current == target {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    ui_kit::button(ui, label, style).clicked()
                };
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::BoardsMates,
                &format!("Boards & Mates ({board_count})"),
            ) {
                state.tab = AssemblyTab::BoardsMates;
            }
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::Interconnects,
                &format!("Interconnects ({ic_count})"),
            ) {
                state.tab = AssemblyTab::Interconnects;
            }
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::Erc3d,
                &format!("ERC & 3D ({err_count}E/{warn_count}W)"),
            ) {
                state.tab = AssemblyTab::Erc3d;
            }
            if tab_btn(ui, state.tab, AssemblyTab::BomPanel, "BOM & Panel") {
                state.tab = AssemblyTab::BomPanel;
            }
        });

        let has_ic_editor = state.tab == AssemblyTab::Interconnects && state.ic_editor.is_some();
        let footer_reserve = if has_ic_editor { 48.0 } else { 0.0 };
        let tab_h = (ctx.content_rect().height() - 340.0 - footer_reserve).clamp(220.0, 420.0);
        ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
        let mut ic_footer_action: Option<bool> = None;
        egui::ScrollArea::vertical()
            .id_salt("asm-tab-scroll")
            .max_height(tab_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let inner_w = (ui.available_width() - 12.0).max(200.0);
                ui.set_max_width(inner_w);
                match state.tab {
                    AssemblyTab::BoardsMates => {
                        render_boards_tab(ctx, ui, state);
                    }
                    AssemblyTab::Interconnects => {
                        render_interconnects_tab(ui, state);
                    }
                    AssemblyTab::Erc3d => {
                        render_erc_tab(ui, state);
                    }
                    AssemblyTab::BomPanel => {
                        render_bom_panel_tab(ctx, ui, state);
                    }
                }
                ui.add_space(12.0);
            });
        if state.tab == AssemblyTab::Interconnects && state.ic_editor.is_some() {
            kit::rule(ui);
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Save interconnect", Button::Primary).clicked() {
                    ic_footer_action = Some(true);
                }
                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                    ic_footer_action = Some(false);
                }
            });
        }
        match ic_footer_action {
            Some(true) => {
                if let Some(draft) = state.ic_editor.clone() {
                    match draft
                        .build_connection()
                        .and_then(|ic| state.upsert_connection(draft.editing_id.as_deref(), ic))
                    {
                        Ok(()) => state.ic_editor = None,
                        Err(e) => state.error = Some(e),
                    }
                }
            }
            Some(false) => {
                state.ic_editor = None;
            }
            None => {}
        }
    });

    if closed {
        state.close();
    }
}

fn render_boards_tab(ctx: &egui::Context, ui: &mut egui::Ui, state: &mut AssemblyInspectorState) {
    kit::section(ui, "asm-add-board", "Add child board", true, None, |ui| {
        kit::row(ui, "Board path", |ui| {
            kit::text_field(
                ui,
                "asm-add-board-path",
                &mut state.add_board_path_input,
                "Path to .sparksmith project",
                false,
            );
        });
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Add board…", Button::Normal).clicked() {
                state.start_pick_add_board(ctx);
            }
            if ui_kit::button(ui, "Add path", Button::Normal).clicked() {
                let raw = state.add_board_path_input.trim().to_owned();
                if raw.is_empty() {
                    state.error = Some("Enter a .sparksmith file path or click Add board…".into());
                } else {
                    match state.add_board_from_path(PathBuf::from(raw)) {
                        Ok(_) => state.add_board_path_input.clear(),
                        Err(e) => state.error = Some(e),
                    }
                }
            }
        });
    });

    let Some(loaded) = &state.loaded else {
        return;
    };

    let mut edit_board: Option<String> = None;
    let mut detach_board: Option<String> = None;
    let mut remove_board_id: Option<String> = None;

    kit::section(
        ui,
        "asm-boards-tree",
        "Child boards & 3D mate tree",
        true,
        Some(loaded.spec.boards.len()),
        |ui| {
            if loaded.spec.boards.is_empty() {
                kit::note(ui, "No child boards added yet.");
            }
            for entry in &loaded.spec.boards {
                let title = entry.title.as_deref().unwrap_or(entry.id.as_str());
                let prefix = entry.effective_prefix();
                let board_mates: Vec<&AssemblyMate> = loaded
                    .spec
                    .mates
                    .iter()
                    .filter(|m| {
                        !m.suppressed
                            && (m.port_a.board_id() == Some(entry.id.as_str())
                                || m.port_b.board_id() == Some(entry.id.as_str()))
                    })
                    .collect();
                let is_mated = board_is_mated(&loaded.spec, &entry.id);
                let mate_desc = if is_mated {
                    let labels: Vec<String> = board_mates
                        .iter()
                        .map(|m| {
                            format!(
                                "{} ↔ {}",
                                m.port_a.display_label(),
                                m.port_b.display_label()
                            )
                        })
                        .collect();
                    format!("↳ Mated ({})", labels.join(", "))
                } else {
                    format!(
                        "{} @ ({:.1}, {:.1}, {:.1}) mm",
                        if entry.grounded { "Grounded" } else { "Free" },
                        entry.initial_pose.origin_nm[0].to_mm_f64(),
                        entry.initial_pose.origin_nm[1].to_mm_f64(),
                        entry.initial_pose.origin_nm[2].to_mm_f64(),
                    )
                };
                kit::value_row(ui, &format!("{prefix} · {title}"), &mate_desc);
                let substrate_desc = match &entry.substrate {
                    BoardSubstrate::Rigid => "Rigid PCB".to_owned(),
                    BoardSubstrate::Flex {
                        thickness_nm,
                        bend_regions,
                        stiffeners,
                    } => format!(
                        "Flex FPC (t={:.2} mm · {} bend(s) · {} stiffener(s))",
                        thickness_nm.to_mm_f64(),
                        bend_regions.len(),
                        stiffeners.len()
                    ),
                    BoardSubstrate::RigidFlex {
                        bend_regions,
                        stiffeners,
                    } => format!(
                        "Rigid-Flex ({} bend(s) · {} stiffener(s))",
                        bend_regions.len(),
                        stiffeners.len()
                    ),
                };
                let source_label = entry
                    .project_path
                    .as_deref()
                    .or(entry.board_id.as_deref())
                    .unwrap_or(entry.id.as_str());
                if let Some(rb) = loaded.resolved.boards.get(&entry.id) {
                    let b = &rb.substrate_aabb;
                    kit::note(
                        ui,
                        &format!(
                            "{substrate_desc} · Source: {source_label} · 3D AABB: ({:.1}, {:.1}, {:.1})..({:.1}, {:.1}, {:.1}) mm · t={:.2} mm",
                            b.min[0],
                            b.min[1],
                            b.min[2],
                            b.max[0],
                            b.max[1],
                            b.max[2],
                            rb.thickness_mm,
                        ),
                    );
                }
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, format!("Edit mate ({})", entry.id), Button::Small)
                        .clicked()
                    {
                        edit_board = Some(entry.id.clone());
                    }
                    if is_mated && ui_kit::button(ui, "Detach mate", Button::Small).clicked() {
                        detach_board = Some(entry.id.clone());
                    }
                    if ui_kit::button(ui, format!("Remove ({})", entry.id), Button::Small).clicked()
                    {
                        remove_board_id = Some(entry.id.clone());
                    }
                });
            }
        },
    );

    if let Some(id) = edit_board
        && let Some(loaded) = &state.loaded
        && let Some(entry) = loaded.spec.board(&id)
    {
        let others: Vec<String> = loaded
            .spec
            .boards
            .iter()
            .filter(|b| b.id != id)
            .map(|b| b.id.clone())
            .collect();
        let resolved_tf = loaded.resolved.boards.get(&id).map(|rb| &rb.transform);
        state.mate_editor = Some(MateEditorDraft::from_entry(entry, resolved_tf, &others));
    }
    if let Some(id) = detach_board
        && let Err(e) = state.detach_board_mate(&id)
    {
        state.error = Some(e);
    }
    if let Some(id) = remove_board_id
        && let Err(e) = state.remove_board(&id)
    {
        state.error = Some(e);
    }

    // Inline Pose / Port Mate Editor section
    let mut apply_pose: Option<(String, bool, Result<TransformSpec, String>)> = None;
    let mut apply_port_mate: Option<(String, Result<AssemblyMate, String>)> = None;
    let mut close_mate = false;
    if let (Some(loaded), Some(draft)) = (&state.loaded, state.mate_editor.as_mut()) {
        let board_id = draft.board_id.clone();
        let other_boards: Vec<(String, String)> = loaded
            .spec
            .boards
            .iter()
            .filter(|b| b.id != board_id)
            .map(|b| (b.id.clone(), format!("{} ({})", b.id, b.effective_prefix())))
            .collect();
        let parent_conns = board_connector_designators(loaded.projects.get(&draft.parent_board));
        let child_conns = board_connector_designators(loaded.projects.get(&board_id));
        let next_mate_id = loaded.spec.next_mate_id("mate-");

        kit::section(
            ui,
            "asm-mate-editor",
            &format!("Pose & port mate editor · {board_id}"),
            true,
            None,
            |ui| {
                let kinds = [
                    (
                        MateKindChoice::GroundedPose,
                        "Grounded / Initial Pose (XYZ + Euler)".to_owned(),
                    ),
                    (MateKindChoice::RigidPortMate, "Rigid Port Mate".to_owned()),
                    (
                        MateKindChoice::CoaxialPortMate,
                        "Coaxial Port Mate (Standoff / Hole)".to_owned(),
                    ),
                    (
                        MateKindChoice::PlanarFlushMate,
                        "Planar Flush Port Mate".to_owned(),
                    ),
                ];
                kit::choice_row(ui, "Mode", &mut draft.kind, &kinds);

                match draft.kind {
                    MateKindChoice::GroundedPose => {
                        kit::check_row(ui, "Grounded (fixed)", &mut draft.grounded);
                        kit::text_row(ui, "Origin X (mm)", &mut draft.origin_mm[0]);
                        kit::text_row(ui, "Origin Y (mm)", &mut draft.origin_mm[1]);
                        kit::text_row(ui, "Origin Z (mm)", &mut draft.origin_mm[2]);
                        kit::text_row(ui, "Rotation X (deg)", &mut draft.rot_deg[0]);
                        kit::text_row(ui, "Rotation Y (deg)", &mut draft.rot_deg[1]);
                        kit::text_row(ui, "Rotation Z (deg)", &mut draft.rot_deg[2]);
                    }
                    MateKindChoice::RigidPortMate
                    | MateKindChoice::CoaxialPortMate
                    | MateKindChoice::PlanarFlushMate => {
                        if !other_boards.is_empty() {
                            if !other_boards.iter().any(|(id, _)| *id == draft.parent_board) {
                                draft.parent_board = other_boards[0].0.clone();
                            }
                            kit::choice_row(
                                ui,
                                "Parent board",
                                &mut draft.parent_board,
                                &other_boards,
                            );
                        } else {
                            kit::note(ui, "Add another board to create a port-to-port mate.");
                        }
                        connector_picker_row(
                            ui,
                            "Parent component",
                            &mut draft.parent_connector,
                            &parent_conns,
                        );
                        kit::text_row(ui, "Parent port", &mut draft.parent_port);
                        connector_picker_row(
                            ui,
                            "Child component",
                            &mut draft.child_connector,
                            &child_conns,
                        );
                        kit::text_row(ui, "Child port", &mut draft.child_port);
                        kit::text_row(ui, "Axial offset (mm)", &mut draft.offset_mm);
                        kit::text_row(ui, "Clocking (deg)", &mut draft.clocking_deg);
                    }
                }

                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Apply", Button::Primary).clicked() {
                        match draft.kind {
                            MateKindChoice::GroundedPose => {
                                apply_pose =
                                    Some((board_id.clone(), draft.grounded, draft.build_pose()));
                            }
                            _ => {
                                apply_port_mate = Some((
                                    board_id.clone(),
                                    draft.build_mate(next_mate_id.clone()),
                                ));
                            }
                        }
                    }
                    if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                        close_mate = true;
                    }
                });
            },
        );
    }

    if let Some((board_id, grounded, built)) = apply_pose {
        match built.and_then(|p| state.apply_board_pose(&board_id, grounded, p)) {
            Ok(()) => state.mate_editor = None,
            Err(e) => state.error = Some(e),
        }
    } else if let Some((board_id, built)) = apply_port_mate {
        match built.and_then(|m| state.add_board_mate(&board_id, m)) {
            Ok(()) => state.mate_editor = None,
            Err(e) => state.error = Some(e),
        }
    } else if close_mate {
        state.mate_editor = None;
    }

    if let Some(loaded) = &state.loaded
        && !loaded.spec.linked_mechanicals.is_empty()
    {
        kit::section(
            ui,
            "asm-linked-mechanicals",
            "Linked mechanical designs",
            false,
            Some(loaded.spec.linked_mechanicals.len()),
            |ui| {
                for mech in &loaded.spec.linked_mechanicals {
                    kit::value_row(ui, mech.display_label(), &mech.source_key());
                }
            },
        );
    }
}

fn connector_picker_row(ui: &mut egui::Ui, label: &str, value: &mut String, options: &[String]) {
    if !options.is_empty() {
        let mut choices: Vec<(String, String)> =
            options.iter().map(|c| (c.clone(), c.clone())).collect();
        if !value.is_empty() && !options.iter().any(|c| c == value) {
            choices.push((value.clone(), format!("{value} (custom)")));
        }
        kit::choice_row(ui, label, value, &choices);
    } else {
        kit::text_row(ui, label, value);
    }
}

fn render_interconnects_tab(ui: &mut egui::Ui, state: &mut AssemblyInspectorState) {
    let Some(loaded) = &state.loaded else {
        return;
    };

    let can_add = !loaded.spec.boards.is_empty();
    let mut open_new: Option<InterconnectKindChoice> = None;
    let mut edit_id: Option<String> = None;
    let mut delete_id: Option<String> = None;

    kit::actions(ui, |ui| {
        ui.add_enabled_ui(can_add, |ui| {
            if ui_kit::button(ui, "Add Wire Harness", Button::Normal).clicked() {
                open_new = Some(InterconnectKindChoice::WireHarness);
            }
            if ui_kit::button(ui, "Add FFC/FPC Ribbon", Button::Normal).clicked() {
                open_new = Some(InterconnectKindChoice::FfcRibbon);
            }
            if ui_kit::button(ui, "Add Board-to-Board", Button::Normal).clicked() {
                open_new = Some(InterconnectKindChoice::BoardToBoard);
            }
        });
    });

    if loaded.spec.connections.is_empty() {
        kit::note(ui, "No connections declared in this assembly manifest.");
    } else {
        // Group resolved connections uniformly by `kind_label`.
        let mut by_id: BTreeMap<&str, &ResolvedInterconnect> = BTreeMap::new();
        for ric in &loaded.report.resolved_interconnects {
            by_id.insert(ric.id.as_str(), ric);
        }
        kit::section(
            ui,
            "asm-interconnects-list",
            "Declared connections",
            true,
            Some(loaded.spec.connections.len()),
            |ui| {
                for ic in &loaded.spec.connections {
                    let id = ic.id();
                    if let Some(ric) = by_id.get(id) {
                        let summary = if ric.summary.is_empty() {
                            format!(
                                "{} · {} pin edge(s) · {} 3D mesh part(s)",
                                ric.kind_label,
                                ric.electrical_edges.len(),
                                ric.mesh_parts.len()
                            )
                        } else {
                            format!("{} · {}", ric.kind_label, ric.summary)
                        };
                        kit::value_row(ui, id, &summary);
                        for f in &ric.mechanical_findings {
                            kit::warning_row(ui, &f.message);
                        }
                        for line in &ric.detail_lines {
                            kit::note(ui, line);
                        }
                    } else {
                        kit::value_row(ui, id, "Declared");
                    }
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, format!("Edit ({id})"), Button::Small).clicked() {
                            edit_id = Some(id.to_owned());
                        }
                        if ui_kit::button(ui, format!("Delete ({id})"), Button::Small).clicked() {
                            delete_id = Some(id.to_owned());
                        }
                    });
                }
            },
        );
    }

    if let Some(kind) = open_new
        && let Some(loaded) = &state.loaded
    {
        state.ic_editor = Some(InterconnectEditorDraft::new_default(loaded, kind));
    }
    if let Some(id) = edit_id
        && let Some(loaded) = &state.loaded
        && let Some(ic) = loaded.spec.connections.iter().find(|ic| ic.id() == id)
    {
        state.ic_editor = Some(InterconnectEditorDraft::from_connection(ic, loaded));
    }
    if let Some(id) = delete_id
        && let Err(e) = state.remove_connection(&id)
    {
        state.error = Some(e);
    }

    // Inline Add / Edit Connection Form
    let mut save_ic: Option<(Option<String>, Result<AssemblyConnection, String>)> = None;
    let mut close_ic = false;
    if let (Some(loaded), Some(draft)) = (&state.loaded, state.ic_editor.as_mut()) {
        let board_opts: Vec<(String, String)> = loaded
            .spec
            .boards
            .iter()
            .map(|b| (b.id.clone(), format!("{} ({})", b.id, b.effective_prefix())))
            .collect();
        let conns_a = board_connector_designators(loaded.projects.get(&draft.board_a));
        let conns_b = board_connector_designators(loaded.projects.get(&draft.board_b));
        let heading = match &draft.editing_id {
            Some(orig) => format!("Edit connection · {orig}"),
            None => "New connection".to_owned(),
        };

        kit::section(ui, "asm-ic-editor", &heading, true, None, |ui| {
            let kinds = [
                (
                    InterconnectKindChoice::WireHarness,
                    "Cable Harness (wire bundle)".to_owned(),
                ),
                (
                    InterconnectKindChoice::FfcRibbon,
                    "Flex Interconnect (FFC / FPC)".to_owned(),
                ),
                (
                    InterconnectKindChoice::BoardToBoard,
                    "Direct Mate (B2B Header / Mezzanine)".to_owned(),
                ),
            ];
            kit::choice_row(ui, "Type", &mut draft.kind, &kinds);
            kit::text_row(ui, "ID", &mut draft.id);

            match draft.kind {
                InterconnectKindChoice::BoardToBoard => {
                    if !board_opts.is_empty() {
                        kit::choice_row(ui, "Board A", &mut draft.board_a, &board_opts);
                        connector_picker_row(ui, "Connector A", &mut draft.connector_a, &conns_a);
                        kit::text_row(ui, "Port A", &mut draft.port_a);
                        kit::choice_row(ui, "Board B", &mut draft.board_b, &board_opts);
                        connector_picker_row(ui, "Connector B", &mut draft.connector_b, &conns_b);
                        kit::text_row(ui, "Port B", &mut draft.port_b);
                    }
                    let maps = [
                        (
                            B2bPinMapChoice::AutoFromGeometry,
                            "Auto from 3D geometry".to_owned(),
                        ),
                        (B2bPinMapChoice::OneToOne, "One-to-One (1 ↔ 1)".to_owned()),
                        (B2bPinMapChoice::Reversed, "Reversed (1 ↔ N)".to_owned()),
                    ];
                    kit::choice_row(ui, "Pin mapping", &mut draft.b2b_pin_map, &maps);
                    kit::check_row(ui, "Isolated (no shared return)", &mut draft.isolated);
                }
                InterconnectKindChoice::FfcRibbon => {
                    if !board_opts.is_empty() {
                        kit::choice_row(ui, "Board A", &mut draft.board_a, &board_opts);
                        connector_picker_row(ui, "Connector A", &mut draft.connector_a, &conns_a);
                        kit::text_row(ui, "Port A", &mut draft.port_a);
                        kit::choice_row(ui, "Board B", &mut draft.board_b, &board_opts);
                        connector_picker_row(ui, "Connector B", &mut draft.connector_b, &conns_b);
                        kit::text_row(ui, "Port B", &mut draft.port_b);
                    }
                    let types = [
                        (
                            FfcCableType::SameSideTypeA,
                            "Type A (same-side contacts)".to_owned(),
                        ),
                        (
                            FfcCableType::OppositeSideTypeD,
                            "Type D (opposite-side contacts)".to_owned(),
                        ),
                    ];
                    kit::choice_row(ui, "Cable type", &mut draft.cable_type, &types);
                    kit::text_row(ui, "Nominal length (mm)", &mut draft.nominal_length_mm);
                    kit::text_row(ui, "Min bend radius (mm)", &mut draft.min_bend_radius_mm);
                    kit::check_row(ui, "Expect Pin 1 → Pin 1", &mut draft.expect_pin1_to_pin1);
                    kit::check_row(ui, "Isolated", &mut draft.isolated);

                    // Live Straight vs FLIPPED! feedback directly from the port-anchored FFC solver.
                    if let Ok(AssemblyConnection::FlexInterconnect {
                        id,
                        port_a,
                        port_b,
                        cable_type,
                        thickness_nm,
                        min_bend_radius_nm,
                        nominal_length_nm,
                        slack_nm,
                        waypoints_nm,
                        ..
                    }) = draft.build_flex_connection()
                    {
                        let refs: BTreeMap<String, &Project> = loaded
                            .projects
                            .iter()
                            .map(|(k, v)| (k.clone(), v))
                            .collect();
                        match ResolvedFfc::resolve(
                            FlexInterconnectInput {
                                id: &id,
                                port_a: &port_a,
                                port_b: &port_b,
                                cable_type,
                                thickness_nm,
                                min_bend_radius_nm,
                                nominal_length_nm,
                                slack_nm,
                                waypoints_nm: &waypoints_nm,
                            },
                            &loaded.resolved,
                            &refs,
                        ) {
                            Ok(resolved_ffc) => match resolved_ffc.pin_order {
                                FfcPinOrder::Straight => {
                                    kit::value_row(
                                        ui,
                                        "Live pin order",
                                        &format!(
                                            "Straight (Pin 1 → Pin 1) · min {:.1} mm",
                                            resolved_ffc.min_required_length_mm
                                        ),
                                    );
                                    kit::note(ui, &resolved_ffc.explanation);
                                }
                                FfcPinOrder::Flipped => {
                                    kit::warning_row(
                                        ui,
                                        &format!(
                                            "FLIPPED! (Pin 1 → Pin {}) · min {:.1} mm — {}",
                                            resolved_ffc.pin_count,
                                            resolved_ffc.min_required_length_mm,
                                            resolved_ffc.explanation,
                                        ),
                                    );
                                }
                            },
                            Err(err) => {
                                kit::note(ui, &format!("Live preview: {err}"));
                            }
                        }
                    }
                }
                InterconnectKindChoice::WireHarness => {
                    kit::text_row(ui, "Harness name", &mut draft.harness_name);
                    kit::text_row(ui, "Sleeve (optional)", &mut draft.harness_sleeve);
                    kit::text_row(
                        ui,
                        "Termination allowance (mm)",
                        &mut draft.harness_termination_mm,
                    );
                    kit::check_row(ui, "Isolated", &mut draft.isolated);

                    if !board_opts.is_empty() {
                        kit::choice_row(ui, "From board", &mut draft.board_a, &board_opts);
                        connector_picker_row(
                            ui,
                            "From connector",
                            &mut draft.connector_a,
                            &conns_a,
                        );
                        kit::choice_row(ui, "To board", &mut draft.board_b, &board_opts);
                        connector_picker_row(ui, "To connector", &mut draft.connector_b, &conns_b);
                    }
                    kit::text_row(ui, "Default AWG", &mut draft.harness_default_awg);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Auto-fill 1:1 pins", Button::Normal).clicked() {
                            draft.autofill_harness_one_to_one(&loaded.projects);
                        }
                        if ui_kit::button(ui, "Add wire", Button::Normal).clicked() {
                            let next = draft.wires.len() + 1;
                            let color = DEFAULT_WIRE_COLORS[(next - 1) % DEFAULT_WIRE_COLORS.len()]
                                .to_owned();
                            draft.wires.push(WireRowDraft {
                                wire_id: format!("W{next}"),
                                from_board: draft.board_a.clone(),
                                from_connector: draft.connector_a.clone(),
                                from_port: draft.port_a.clone(),
                                from_pin: next.to_string(),
                                to_board: draft.board_b.clone(),
                                to_connector: draft.connector_b.clone(),
                                to_port: draft.port_b.clone(),
                                to_pin: next.to_string(),
                                awg: draft.harness_default_awg.clone(),
                                color,
                            });
                        }
                    });

                    let mut remove_wire_idx: Option<usize> = None;
                    for (idx, w) in draft.wires.iter_mut().enumerate() {
                        kit::value_row(
                            ui,
                            &format!("Wire {}", idx + 1),
                            &format!(
                                "{} · {}.{}[{}] → {}.{}[{}]",
                                w.wire_id,
                                w.from_board,
                                w.from_connector,
                                w.from_pin,
                                w.to_board,
                                w.to_connector,
                                w.to_pin
                            ),
                        );
                        kit::text_row(ui, &format!("W{} ID", idx + 1), &mut w.wire_id);
                        kit::text_row(ui, &format!("W{} From pin", idx + 1), &mut w.from_pin);
                        kit::text_row(ui, &format!("W{} To pin", idx + 1), &mut w.to_pin);
                        kit::text_row(ui, &format!("W{} AWG", idx + 1), &mut w.awg);
                        kit::text_row(ui, &format!("W{} Color", idx + 1), &mut w.color);
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, format!("Remove wire {}", idx + 1), Button::Small)
                                .clicked()
                            {
                                remove_wire_idx = Some(idx);
                            }
                        });
                    }
                    if let Some(idx) = remove_wire_idx {
                        draft.wires.remove(idx);
                    }
                }
            }

            // Save/Cancel actions are pinned below the tab scroll area so they are never clipped.
        });
    }

    let _ = (&mut save_ic, &mut close_ic);

    if let Some((editing_id, built)) = save_ic {
        match built.and_then(|ic| state.upsert_connection(editing_id.as_deref(), ic)) {
            Ok(()) => state.ic_editor = None,
            Err(e) => state.error = Some(e),
        }
    } else if close_ic {
        state.ic_editor = None;
    }
}

fn verification_pill_status(
    board_count: usize,
    err_count: usize,
    warn_count: usize,
    passed: bool,
    dirty: bool,
) -> (Option<Level>, String) {
    let suffix = if dirty { " · unsaved" } else { "" };
    if board_count == 0 {
        (None, "Empty — add a board to solve".to_owned())
    } else if !passed || err_count > 0 {
        (
            Some(Level::Error),
            format!("FAIL · {err_count} error(s) · {warn_count} warning(s){suffix}"),
        )
    } else if warn_count > 0 {
        (
            Some(Level::Warning),
            format!("PASS · {warn_count} warning(s){suffix}"),
        )
    } else {
        (
            Some(Level::Ok),
            format!("PASS · 0 errors · 0 warnings{suffix}"),
        )
    }
}

/// Build hop-by-hop cross-board net traces with inline voltage, return-path, and pin-flip flags.
pub fn build_cross_board_net_traces(loaded: &LoadedAssembly) -> Vec<CrossBoardNetTrace> {
    let mut ffc_by_id: BTreeMap<&str, &ResolvedFfc> = BTreeMap::new();
    for ffc in &loaded.report.resolved_ffcs {
        ffc_by_id.insert(ffc.id.as_str(), ffc);
    }
    let mut harness_by_id: BTreeMap<&str, &ResolvedHarness> = BTreeMap::new();
    for h in &loaded.report.resolved_harnesses {
        harness_by_id.insert(h.id.as_str(), h);
    }
    let missing_return_ics: std::collections::BTreeSet<&str> = loaded
        .report
        .findings
        .iter()
        .filter(|f| f.code == "assembly.missing_return_path")
        .filter_map(|f| f.interconnect.as_deref())
        .collect();
    let flipped_ics: std::collections::BTreeSet<&str> = loaded
        .report
        .findings
        .iter()
        .filter(|f| f.code == "assembly.ffc_pin_order_flipped")
        .filter_map(|f| f.interconnect.as_deref())
        .collect();

    let mut traces = Vec::with_capacity(loaded.report.cross_board_nets.len());
    for net in &loaded.report.cross_board_nets {
        let member_set: std::collections::BTreeSet<(&str, &str)> = net
            .members
            .iter()
            .map(|m| (m.board_id.as_str(), m.net_name.as_str()))
            .collect();
        let boards: Vec<String> = net
            .members
            .iter()
            .map(|m| m.board_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        // Detect voltage domain mismatch across merged power rails.
        let mut mv_set: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for m in &net.members {
            if let NetDomain::PowerMv(mv) = m.domain {
                mv_set.insert(mv);
            }
        }
        let voltage_mismatch = if mv_set.len() >= 2 {
            let labels: Vec<String> = mv_set
                .iter()
                .map(|mv| format!("{:.2}V", f64::from(*mv) / 1000.0))
                .collect();
            Some(format!("Voltage mismatch: {}", labels.join(" ↔ ")))
        } else {
            None
        };

        let mut hops = Vec::new();
        let mut any_missing_return = false;
        let mut any_pin_flipped = false;

        for ric in &loaded.report.resolved_interconnects {
            if !net.via_interconnects.iter().any(|id| id == &ric.id) {
                continue;
            }
            let ic_flipped = flipped_ics.contains(ric.id.as_str())
                || ffc_by_id
                    .get(ric.id.as_str())
                    .is_some_and(|f| f.pin_order == FfcPinOrder::Flipped);
            let ic_missing_return = missing_return_ics.contains(ric.id.as_str());
            let ic_summary = if let Some(ffc) = ffc_by_id.get(ric.id.as_str()) {
                let order = match ffc.pin_order {
                    FfcPinOrder::Straight => "Straight",
                    FfcPinOrder::Flipped => "FLIPPED",
                };
                format!("{order}, {:.1} mm", ffc.min_required_length_mm)
            } else if let Some(h) = harness_by_id.get(ric.id.as_str()) {
                format!("Harness, {:.1} mm", h.total_wire_length_mm)
            } else if !ric.summary.is_empty() {
                ric.summary.clone()
            } else {
                ric.kind_label.clone()
            };

            for edge in &ric.electrical_edges {
                let net_a = connector_pin_net_name(
                    loaded.projects.get(&edge.from_board),
                    &edge.from_connector,
                    &edge.from_pin,
                );
                let net_b = connector_pin_net_name(
                    loaded.projects.get(&edge.to_board),
                    &edge.to_connector,
                    &edge.to_pin,
                );
                let (Some(na), Some(nb)) = (net_a, net_b) else {
                    continue;
                };
                if member_set.contains(&(edge.from_board.as_str(), na.as_str()))
                    || member_set.contains(&(edge.to_board.as_str(), nb.as_str()))
                {
                    any_missing_return |= ic_missing_return;
                    any_pin_flipped |= ic_flipped;
                    hops.push(CrossBoardHop {
                        from_board: edge.from_board.clone(),
                        from_connector: edge.from_connector.clone(),
                        from_pin: edge.from_pin.clone(),
                        from_net: na,
                        interconnect_id: ric.id.clone(),
                        interconnect_summary: ic_summary.clone(),
                        to_board: edge.to_board.clone(),
                        to_connector: edge.to_connector.clone(),
                        to_pin: edge.to_pin.clone(),
                        to_net: nb,
                        pin_flipped: ic_flipped,
                        missing_return_path: ic_missing_return,
                    });
                }
            }
        }

        // Anchor 3D jump point from first relevant finding `at_mm` or first board center.
        let at_mm = loaded
            .report
            .findings
            .iter()
            .find(|f| {
                f.at_mm.is_some()
                    && f.interconnect
                        .as_ref()
                        .is_some_and(|ic| net.via_interconnects.contains(ic))
            })
            .and_then(|f| f.at_mm)
            .or_else(|| {
                boards
                    .first()
                    .and_then(|b| loaded.resolved.boards.get(b))
                    .map(|rb| rb.substrate_aabb.center())
            });

        traces.push(CrossBoardNetTrace {
            canonical_name: net.canonical_name.clone(),
            boards,
            hops,
            voltage_mismatch,
            missing_return_path: any_missing_return,
            pin_flipped: any_pin_flipped,
            at_mm,
        });
    }
    traces
}

/// Build the canonical JSON net index uploaded in `CreateAssemblyRequest::net_index`.
pub fn build_net_index_json(loaded: &LoadedAssembly) -> serde_json::Value {
    let traces = build_cross_board_net_traces(loaded);
    let nets: Vec<serde_json::Value> = traces
        .iter()
        .map(|t| {
            serde_json::json!({
                "canonical_name": t.canonical_name,
                "boards": t.boards,
                "hops": t.hops.iter().map(CrossBoardHop::format_trace).collect::<Vec<_>>(),
                "voltage_mismatch": t.voltage_mismatch,
                "missing_return_path": t.missing_return_path,
                "pin_flipped": t.pin_flipped,
                "at_mm": t.at_mm,
            })
        })
        .collect();
    serde_json::json!({ "nets": nets })
}

fn connector_pin_net_name(
    project: Option<&Project>,
    designator: &str,
    pin_number: &str,
) -> Option<String> {
    let project = project?;
    let inst = project
        .instances
        .iter()
        .find(|i| i.designator == designator)?;
    let resolved = sparksmith_core::instances::resolve(&project.library, inst).ok()?;
    let target_terminal = if let Some(phys) = resolved.physical {
        phys.footprint
            .definition
            .pads
            .iter()
            .find(|p| p.number == pin_number)
            .and_then(|p| p.terminal)
            .and_then(|pkg_term| phys.binding.definition.terminal_of(pkg_term))
    } else {
        None
    }
    .or_else(|| {
        pin_number
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| resolved.component.definition.terminals.get(idx))
            .map(|t| t.id)
    })?;
    let endpoint = sparksmith_core::ids::Endpoint {
        instance: inst.id,
        terminal: target_terminal,
    };
    project
        .nets
        .iter()
        .find(|net| net.terminals.contains(&endpoint))
        .map(|net| net.name.clone())
}

fn render_erc_tab(ui: &mut egui::Ui, state: &mut AssemblyInspectorState) {
    let Some(loaded) = state.loaded.as_ref() else {
        return;
    };
    let errors: Vec<AssemblyFinding> = loaded.report.errors().cloned().collect();
    let warnings: Vec<AssemblyFinding> = loaded.report.warnings().cloned().collect();
    let stale_or_missing = loaded.missing_or_stale_boards();
    let solve_err = loaded.solve_error.clone();
    let traces = build_cross_board_net_traces(loaded);
    let net_graph = loaded.report.net_graph.clone();
    let bridges = loaded.spec.net_bridges.clone();
    let board_ids: Vec<String> = loaded.spec.boards.iter().map(|b| b.id.clone()).collect();

    let mut actions: Vec<AssemblyUiAction> = Vec::new();
    let mut approve_finding: Option<AssemblyFinding> = None;
    let mut highlight_net_name: Option<String> = None;
    let mut remove_bridge_id: Option<String> = None;
    let mut update_bridge_purpose: Option<(String, NetBridgePurpose)> = None;
    let mut create_bridge: Option<NetBridge> = None;

    if let Some(solve_err) = &solve_err {
        kit::section(
            ui,
            "asm-solve-error",
            "Validation & solver error",
            true,
            Some(1),
            |ui| {
                kit::refusal_wrapped(ui, solve_err);
            },
        );
    }

    if !stale_or_missing.is_empty() {
        kit::section(
            ui,
            "asm-pinned-refs",
            "Missing or stale board references",
            true,
            Some(stale_or_missing.len()),
            |ui| {
                for (_, reason) in &stale_or_missing {
                    kit::refusal_wrapped(ui, reason);
                }
            },
        );
    }

    kit::section(
        ui,
        "asm-erc-errors",
        "Errors",
        true,
        Some(errors.len()),
        |ui| {
            if errors.is_empty() {
                kit::note(ui, "No cross-board ERC or 3D collision errors.");
            } else {
                for f in &errors {
                    let mut text = f.message.clone();
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::refusal_wrapped(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
                    render_finding_jump_actions(ui, f, loaded, &mut actions);
                }
            }
        },
    );

    kit::section(
        ui,
        "asm-erc-warnings",
        "Warnings",
        true,
        Some(warnings.len()),
        |ui| {
            if warnings.is_empty() {
                kit::note(ui, "No warnings.");
            } else {
                for f in &warnings {
                    let mut text = f.message.clone();
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::warning_row(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
                    if f.code == "assembly.net_name_mismatch"
                        && parse_net_name_mismatch_finding(f).is_some()
                    {
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Approve as Net Bridge", Button::Primary)
                                .clicked()
                            {
                                approve_finding = Some(f.clone());
                            }
                        });
                    }
                    render_finding_jump_actions(ui, f, loaded, &mut actions);
                }
            }
        },
    );

    kit::section(
        ui,
        "asm-net-bridges",
        "Net Bridges",
        false,
        Some(bridges.len()),
        |ui| {
            let purpose_choices = [
                (NetBridgePurpose::SignalAlias, "Signal Alias".to_owned()),
                (NetBridgePurpose::StarGround, "Star Ground".to_owned()),
                (NetBridgePurpose::KelvinSense, "Kelvin Sense".to_owned()),
                (NetBridgePurpose::ShieldBond, "Shield Bond".to_owned()),
                (NetBridgePurpose::SupplyJoin, "Supply Join".to_owned()),
            ];
            if bridges.is_empty() {
                kit::note(
                    ui,
                    "No explicit cross-board Net Bridges declared. Approve a net_name_mismatch warning above or add one below.",
                );
            } else {
                for br in &bridges {
                    let pair = format!("{}:{} ↔ {}:{}", br.board_a, br.net_a, br.board_b, br.net_b);
                    kit::value_row(ui, &br.id, &pair);
                    let mut purpose = br.purpose;
                    if kit::choice_row(ui, "Purpose", &mut purpose, &purpose_choices)
                        && purpose != br.purpose
                    {
                        update_bridge_purpose = Some((br.id.clone(), purpose));
                    }
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Remove bridge", Button::Small).clicked() {
                            remove_bridge_id = Some(br.id.clone());
                        }
                    });
                }
            }
            if board_ids.len() >= 2 {
                kit::rule(ui);
                if state.bridge_draft.board_a.is_empty() {
                    state.bridge_draft.board_a = board_ids[0].clone();
                }
                if state.bridge_draft.board_b.is_empty() {
                    state.bridge_draft.board_b = board_ids[1].clone();
                }
                let board_choices: Vec<(String, String)> =
                    board_ids.iter().map(|b| (b.clone(), b.clone())).collect();
                kit::choice_row(
                    ui,
                    "Board A",
                    &mut state.bridge_draft.board_a,
                    &board_choices,
                );
                kit::text_row(ui, "Net A", &mut state.bridge_draft.net_a);
                kit::choice_row(
                    ui,
                    "Board B",
                    &mut state.bridge_draft.board_b,
                    &board_choices,
                );
                kit::text_row(ui, "Net B", &mut state.bridge_draft.net_b);
                kit::choice_row(
                    ui,
                    "Purpose",
                    &mut state.bridge_draft.purpose,
                    &purpose_choices,
                );
                let can_add = !state.bridge_draft.board_a.is_empty()
                    && !state.bridge_draft.board_b.is_empty()
                    && !state.bridge_draft.net_a.trim().is_empty()
                    && !state.bridge_draft.net_b.trim().is_empty();
                kit::actions(ui, |ui| {
                    ui.add_enabled_ui(can_add, |ui| {
                        if ui_kit::button(ui, "Add Net Bridge", Button::Small).clicked() {
                            create_bridge = Some(NetBridge {
                                id: String::new(),
                                connection_id: None,
                                board_a: state.bridge_draft.board_a.clone(),
                                net_a: state.bridge_draft.net_a.trim().to_owned(),
                                board_b: state.bridge_draft.board_b.clone(),
                                net_b: state.bridge_draft.net_b.trim().to_owned(),
                                purpose: state.bridge_draft.purpose,
                                note: (!state.bridge_draft.note.trim().is_empty())
                                    .then(|| state.bridge_draft.note.trim().to_owned()),
                            });
                        }
                    });
                });
            }
        },
    );

    let _ = FindingSeverity::Error;
    kit::section(
        ui,
        "asm-cross-nets",
        "Cross-board netlist & hop trace",
        true,
        Some(traces.len()),
        |ui| {
            if traces.is_empty() {
                kit::note(ui, "No cross-board nets resolved yet.");
            }
            for trace in &traces {
                let header = if trace.boards.is_empty() {
                    "Single-board".to_owned()
                } else {
                    trace.boards.join(" ↔ ")
                };
                let is_selected = state
                    .selected_cross_net_idx
                    .and_then(|idx| net_graph.nets.get(idx))
                    .is_some_and(|n| n.canonical_name == trace.canonical_name);
                kit::value_row(ui, &trace.canonical_name, &header);

                // Inline ERC flags (voltage mismatch, missing return path, pin-flip).
                if let Some(vm) = &trace.voltage_mismatch {
                    kit::refusal_wrapped(ui, vm);
                }
                if trace.missing_return_path {
                    kit::refusal_wrapped(ui, "Missing GND return path across interconnect");
                }
                if trace.pin_flipped {
                    kit::warning_row(ui, "Pin-order FLIPPED on FFC/FPC interconnect");
                }

                for hop in &trace.hops {
                    kit::note(ui, &hop.format_trace());
                }

                kit::actions(ui, |ui| {
                    let hl_style = if is_selected {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    if ui_kit::button(ui, "Highlight 3D", hl_style).clicked() {
                        highlight_net_name = Some(trace.canonical_name.clone());
                    }
                    if let Some(occ_a) = trace.boards.first()
                        && let Ok(board_a) = loaded.resolve_occurrence_board_id(occ_a)
                        && ui_kit::button(ui, format!("Board A ({occ_a})"), Button::Small).clicked()
                    {
                        let conn_a = trace
                            .hops
                            .first()
                            .filter(|h| h.from_board == *occ_a)
                            .map(|h| h.from_connector.clone());
                        actions.push(AssemblyUiAction::JumpToBoard {
                            board_id: board_a,
                            net_name: Some(trace.canonical_name.clone()),
                            connector: conn_a,
                        });
                    }
                    if let Some(occ_b) = trace.boards.get(1)
                        && let Ok(board_b) = loaded.resolve_occurrence_board_id(occ_b)
                        && ui_kit::button(ui, format!("Board B ({occ_b})"), Button::Small).clicked()
                    {
                        let conn_b = trace
                            .hops
                            .first()
                            .filter(|h| h.to_board == *occ_b)
                            .map(|h| h.to_connector.clone());
                        actions.push(AssemblyUiAction::JumpToBoard {
                            board_id: board_b,
                            net_name: Some(trace.canonical_name.clone()),
                            connector: conn_b,
                        });
                    }
                    if let Some(at_mm) = trace.at_mm
                        && ui_kit::button(ui, "Focus 3D", Button::Small).clicked()
                    {
                        let member = trace
                            .hops
                            .first()
                            .map(|h| AssemblyMemberRef::Interconnect(h.interconnect_id.clone()));
                        actions.push(AssemblyUiAction::FocusAssembly3d { at_mm, member });
                    }
                });
            }
        },
    );

    state.pending_actions.extend(actions);
    if let Some(name) = highlight_net_name
        && let Some(idx) = net_graph.nets.iter().position(|n| n.canonical_name == name)
    {
        if state.selected_cross_net_idx == Some(idx) {
            state.select_cross_board_net(None, None);
        } else {
            state.select_cross_board_net(Some(idx), None);
        }
    }
    if let Some(finding) = approve_finding
        && let Err(err) = state.approve_net_name_mismatch(&finding, None)
    {
        state.error = Some(err);
    }
    if let Some((id, purpose)) = update_bridge_purpose
        && let Err(err) = state.set_net_bridge_purpose(&id, purpose)
    {
        state.error = Some(err);
    }
    if let Some(id) = remove_bridge_id
        && let Err(err) = state.remove_net_bridge(&id)
    {
        state.error = Some(err);
    }
    if let Some(bridge) = create_bridge {
        match state.add_net_bridge(bridge) {
            Ok(_) => {
                state.bridge_draft.net_a.clear();
                state.bridge_draft.net_b.clear();
                state.bridge_draft.note.clear();
            }
            Err(err) => state.error = Some(err),
        }
    }
}

fn render_finding_jump_actions(
    ui: &mut egui::Ui,
    finding: &sparksmith_assembly::AssemblyFinding,
    loaded: &LoadedAssembly,
    actions: &mut Vec<AssemblyUiAction>,
) {
    let at_mm = finding.at_mm.or_else(|| {
        finding
            .boards
            .first()
            .and_then(|b| loaded.resolved.boards.get(b))
            .map(|rb| rb.substrate_aabb.center())
    });
    if finding.boards.is_empty() && at_mm.is_none() {
        return;
    }
    kit::actions(ui, |ui| {
        if let Some(occ_a) = finding.boards.first()
            && let Ok(board_a) = loaded.resolve_occurrence_board_id(occ_a)
            && ui_kit::button(ui, format!("Open {occ_a}"), Button::Small).clicked()
        {
            actions.push(AssemblyUiAction::JumpToBoard {
                board_id: board_a,
                net_name: None,
                connector: None,
            });
        }
        if let Some(occ_b) = finding.boards.get(1)
            && let Ok(board_b) = loaded.resolve_occurrence_board_id(occ_b)
            && ui_kit::button(ui, format!("Open {occ_b}"), Button::Small).clicked()
        {
            actions.push(AssemblyUiAction::JumpToBoard {
                board_id: board_b,
                net_name: None,
                connector: None,
            });
        }
        if let Some(at) = at_mm
            && ui_kit::button(ui, "Focus 3D", Button::Small).clicked()
        {
            let member = finding
                .interconnect
                .as_ref()
                .map(|id| AssemblyMemberRef::Interconnect(id.clone()))
                .or_else(|| {
                    finding
                        .boards
                        .first()
                        .map(|id| AssemblyMemberRef::Board(id.clone()))
                });
            actions.push(AssemblyUiAction::FocusAssembly3d { at_mm: at, member });
        }
    });
}

fn render_bom_panel_tab(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut AssemblyInspectorState,
) {
    kit::section(
        ui,
        "asm-output-dir",
        "Export destination",
        true,
        None,
        |ui| {
            kit::row(ui, "Output folder", |ui| {
                kit::text_field(
                    ui,
                    "asm-export-dir",
                    &mut state.export_dir_input,
                    "Output directory path",
                    false,
                );
            });
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Choose folder…", Button::Normal).clicked() {
                    state.start_pick_export_dir(ctx);
                }
            });
        },
    );

    if let Some(loaded) = &state.loaded {
        let line_count = loaded.unified_bom.lines.len();
        let ffc_count = loaded.unified_bom.ffc_ribbons.len();
        let wire_count = loaded.unified_bom.harness_wires.len();
        kit::section(
            ui,
            "asm-bom-export",
            "Unified BOM & Cut-List",
            true,
            Some(line_count),
            |ui| {
                kit::value_row(
                    ui,
                    "Rollup",
                    &format!(
                        "{line_count} BOM lines · {ffc_count} FFC · {wire_count} harness wires"
                    ),
                );
                kit::list_frame(ui, loaded.unified_bom.lines.len(), 6, |ui, idx| {
                    if let Some(line) = loaded.unified_bom.lines.get(idx) {
                        let t = sparksmith_ui::theme::Tokens::get();
                        let part = if line.mpn.is_empty() {
                            line.value.as_str()
                        } else {
                            line.mpn.as_str()
                        };
                        let refs = line.designators.join(", ");
                        let summary =
                            format!("{}× {} ({}) · {}", line.quantity, part, line.package, refs);
                        let resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&summary)
                                    .font(egui::FontId::proportional(t.font_small))
                                    .color(t.form_ink),
                            )
                            .truncate(),
                        );
                        resp.on_hover_text(format!(
                            "{}× {} ({})\nDesignators ({}): {}",
                            line.quantity,
                            part,
                            line.package,
                            line.designators.len(),
                            refs
                        ));
                    }
                });
            },
        );
    }

    let release_blocker = state
        .loaded
        .as_ref()
        .and_then(|l| l.check_release_ready().err());
    if let Some(reason) = &release_blocker {
        kit::refusal_wrapped(ui, reason);
    }

    kit::actions(ui, |ui| {
        ui.add_enabled_ui(release_blocker.is_none(), |ui| {
            if ui_kit::button(ui, "Export Unified BOM & Cut-List", Button::Normal).clicked() {
                let out_dir = PathBuf::from(state.export_dir_input.trim());
                if out_dir.as_os_str().is_empty() {
                    state.error = Some("Choose an output folder first".into());
                } else {
                    match state.export_unified_bom(&out_dir) {
                        Ok(files) => {
                            toast::post(
                                ctx,
                                Level::Ok,
                                format!("Wrote {} assembly BOM file(s)", files.len()),
                                Vec::new(),
                            );
                            state.status_note = Some(format!(
                                "Exported {} BOM/cut-list file(s) to {}",
                                files.len(),
                                out_dir.display()
                            ));
                        }
                        Err(e) => state.error = Some(e),
                    }
                }
            }
        });
    });

    let plan_stale = state.panel_plan_is_stale();
    kit::section(
        ui,
        "asm-mixed-panel",
        "Mixed-board panelization",
        true,
        None,
        |ui| {
            let prefs = [
                (AssemblyPanelPrefer::Auto, "Auto".to_owned()),
                (AssemblyPanelPrefer::VScore, "V-Score".to_owned()),
                (AssemblyPanelPrefer::MouseBite, "Mouse-Bite".to_owned()),
                (AssemblyPanelPrefer::Hybrid, "Hybrid".to_owned()),
            ];
            kit::choice_row(ui, "Depanelization", &mut state.panel_prefer, &prefs);
            kit::check_row(
                ui,
                "Include ODB++ v8.1 STEP-REPEAT",
                &mut state.panel_include_odb,
            );
            if plan_stale {
                kit::warning_row(
                    ui,
                    "Assembly boards or depanelization preference changed since last preview. Click Preview Mixed Panel again before exporting.",
                );
            }
            if let Some(plan) = &state.panel_plan {
                let s = &plan.suggestion;
                let util = f64::from(s.utilization_ppm) / 10_000.0;
                kit::value_row(
                    ui,
                    "Preview",
                    &format!(
                        "{:.1} × {:.1} mm · {} boards ({} slots) · {:.1}% util · {} V-score / {} tabs",
                        s.panel_width_nm.to_mm_f64(),
                        s.panel_height_nm.to_mm_f64(),
                        s.distinct_boards,
                        s.unit_count,
                        util,
                        s.resolved.vscores.len(),
                        s.resolved.mouse_bite_holes.len(),
                    ),
                );
            }
            let can_panelize = !plan_stale && release_blocker.is_none();
            kit::actions(ui, |ui| {
                ui.add_enabled_ui(release_blocker.is_none(), |ui| {
                    if ui_kit::button(ui, "Preview Mixed Panel", Button::Normal).clicked()
                        && let Err(e) = state.preview_mixed_panel()
                    {
                        state.error = Some(e);
                    }
                });
                ui.add_enabled_ui(can_panelize, |ui| {
                    if ui_kit::button(ui, "Panelize Assembly (Mixed Panel)", Button::Primary)
                        .clicked()
                    {
                        let out_dir = PathBuf::from(state.export_dir_input.trim());
                        if out_dir.as_os_str().is_empty() {
                            state.error = Some("Choose an output folder first".into());
                        } else {
                            match state.export_mixed_panel(&out_dir) {
                                Ok(files) => {
                                    toast::post(
                                        ctx,
                                        Level::Ok,
                                        format!("Wrote {} mixed-panel files", files.len()),
                                        Vec::new(),
                                    );
                                    state.status_note = Some(format!(
                                        "Panelized assembly: {} files written",
                                        files.len()
                                    ));
                                }
                                Err(e) => state.error = Some(e),
                            }
                        }
                    }
                });
            });
        },
    );

    let has_boards = state
        .loaded
        .as_ref()
        .is_some_and(|l| !l.spec.boards.is_empty());
    let has_harnesses = state.loaded.as_ref().is_some_and(|l| {
        l.spec
            .connections
            .iter()
            .any(|ic| matches!(ic, AssemblyConnection::CableHarness { .. }))
    });
    kit::section(
        ui,
        "asm-3d-harness-export",
        "3D Assembly & Harness Export",
        true,
        None,
        |ui| {
            kit::note(
                ui,
                "Export the full multi-board Studio PBR 3D assembly (.glb) or native parametric SolidCraft wire-harness routes (.sc).",
            );
            kit::actions(ui, |ui| {
                ui.add_enabled_ui(has_boards && release_blocker.is_none(), |ui| {
                    if ui_kit::button(ui, "Export Assembly .glb", Button::Normal).clicked() {
                        let out_dir = PathBuf::from(state.export_dir_input.trim());
                        if out_dir.as_os_str().is_empty() {
                            state.error = Some("Choose an output folder first".into());
                        } else {
                            match state.export_assembly_glb_to(&out_dir) {
                                Ok(path) => {
                                    toast::post(
                                        ctx,
                                        Level::Ok,
                                        "Exported 3D assembly .glb",
                                        Vec::new(),
                                    );
                                    state.status_note =
                                        Some(format!("Exported {}", path.display()));
                                }
                                Err(e) => state.error = Some(e),
                            }
                        }
                    }
                });
                ui.add_enabled_ui(has_harnesses && release_blocker.is_none(), |ui| {
                    if ui_kit::button(ui, "Export Wire Harness .sc", Button::Normal).clicked() {
                        let out_dir = PathBuf::from(state.export_dir_input.trim());
                        if out_dir.as_os_str().is_empty() {
                            state.error = Some("Choose an output folder first".into());
                        } else {
                            match state.export_wire_harness_sc_to(&out_dir) {
                                Ok(path) => {
                                    toast::post(
                                        ctx,
                                        Level::Ok,
                                        "Exported wire harness .sc",
                                        Vec::new(),
                                    );
                                    state.status_note =
                                        Some(format!("Exported {}", path.display()));
                                }
                                Err(e) => state.error = Some(e),
                            }
                        }
                    }
                });
            });
        },
    );

    if !state.written_files.is_empty() {
        kit::section(
            ui,
            "asm-written-files",
            "Written files",
            true,
            Some(state.written_files.len()),
            |ui| {
                kit::list_frame(ui, state.written_files.len(), 8, |ui, idx| {
                    if let Some(f) = state.written_files.get(idx) {
                        kit::summary_row(ui, f, None);
                    }
                });
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Live 3D Assembly Workspace (`Workspace::Assembly`), Gizmos, Snapping & Pins
// ---------------------------------------------------------------------------

impl AssemblyInspectorState {
    /// Drain queued UI actions emitted during the current frame.
    pub fn take_actions(&mut self) -> Vec<AssemblyUiAction> {
        std::mem::take(&mut self.pending_actions)
    }

    /// Return any missing or stale board references blocking release / Hub sync.
    pub fn missing_or_stale_boards(&self) -> Vec<(String, String)> {
        self.loaded
            .as_ref()
            .map(LoadedAssembly::missing_or_stale_boards)
            .unwrap_or_default()
    }

    /// Synchronize the live assembly state with the open [`crate::app::workspace::ProjectWorkspace`]
    /// so every child PCB renders from the exact same board revisions used by clearance checks,
    /// fabrication, and export.
    ///
    /// Strictly honors [`Self::active_assembly_id`] and never silently falls back
    /// to assembly index 0 when parsing fails or a selected assembly is missing.
    pub(crate) fn sync_from_workspace(
        &mut self,
        workspace: &crate::app::workspace::ProjectWorkspace,
        active_engine: &sparksmith_core::Engine,
        document_epoch: u64,
    ) {
        let sync_key = (
            document_epoch,
            workspace.generation,
            active_engine.revision(),
            self.active_assembly_id.clone(),
        );
        if self.loaded.is_some()
            && !self.pending_workspace_commit
            && self.workspace_synced_key.as_ref() == Some(&sync_key)
        {
            return;
        }
        // Only overwrite an externally opened `.sparksmith-asm.json` if none is loaded yet
        // or the loaded assembly is workspace-backed (`path.is_none()`).
        if self.loaded.as_ref().is_some_and(|l| l.path.is_some()) {
            return;
        }

        // 1. Collect live board snapshots from `ProjectWorkspace` + `active_engine`.
        let mut live_projects: BTreeMap<String, Project> = BTreeMap::new();
        let mut live_drafts: BTreeMap<String, Drafts> = BTreeMap::new();
        let mut live_revs: BTreeMap<String, String> = BTreeMap::new();

        for id in &workspace.order {
            let Some(slot) = workspace.boards.get(id) else {
                continue;
            };
            let (proj, drafts) = if id == &workspace.active_board {
                (
                    active_engine.project().clone(),
                    active_engine.drafts().clone(),
                )
            } else if let Some(eng) = slot.engine.as_ref() {
                (eng.project().clone(), eng.drafts().clone())
            } else {
                continue;
            };
            live_revs.insert(id.clone(), hash_project_revision(&proj));
            live_projects.insert(id.clone(), proj);
            live_drafts.insert(id.clone(), drafts);
        }

        // 2. Load the selected embedded assembly manifest (strictly by `active_assembly_id`,
        //    never silently falling back to index 0 on missing/corrupt manifest).
        let selected_manifest = if let Some(selected_id) = self.active_assembly_id.as_deref() {
            if let Some(entry) = workspace.assemblies.iter().find(|a| a.id == selected_id) {
                Some(entry)
            } else if !workspace.assemblies.is_empty() {
                self.loaded = None;
                self.error = Some(format!(
                    "Assembly '{selected_id}' was not found in the open project."
                ));
                self.workspace_synced_key = Some(sync_key);
                return;
            } else {
                None
            }
        } else if let Some(first) = workspace.assemblies.first() {
            self.active_assembly_id = Some(first.id.clone());
            Some(first)
        } else {
            None
        };

        let spec = if let Some(entry) = selected_manifest {
            let Some(bytes) = workspace.extra_entries.get(&entry.path) else {
                self.loaded = None;
                self.error = Some(format!(
                    "Embedded assembly '{}' ('{}') is missing its manifest payload.",
                    entry.id, entry.path
                ));
                self.workspace_synced_key = Some((
                    document_epoch,
                    workspace.generation,
                    active_engine.revision(),
                    self.active_assembly_id.clone(),
                ));
                return;
            };
            match serde_json::from_slice::<AssemblySpec>(bytes.as_slice()) {
                Ok(parsed) => parsed,
                Err(err) => {
                    self.loaded = None;
                    self.error = Some(format!(
                        "Failed to parse assembly '{}' ('{}'): {err}",
                        entry.id, entry.path
                    ));
                    self.workspace_synced_key = Some((
                        document_epoch,
                        workspace.generation,
                        active_engine.revision(),
                        self.active_assembly_id.clone(),
                    ));
                    return;
                }
            }
        } else if let Some(existing) = self.loaded.as_ref().filter(|l| l.path.is_none()) {
            let mut next = existing.spec.clone();
            // Ensure all workspace boards are present in the live spec.
            let mut cursor_x = next
                .boards
                .iter()
                .filter_map(|b| existing.resolved.boards.get(&b.id))
                .map(|rb| rb.substrate_aabb.max[0])
                .fold(0.0_f64, f64::max);
            for (idx, id) in workspace.order.iter().enumerate() {
                if !next
                    .boards
                    .iter()
                    .any(|b| b.board_id.as_deref() == Some(id.as_str()) || b.id == *id)
                {
                    let slot_name = workspace
                        .boards
                        .get(id)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| id.clone());
                    let ox = if next.boards.is_empty() {
                        0.0
                    } else {
                        cursor_x + 18.0
                    };
                    let width_mm = live_projects
                        .get(id)
                        .map(|p| p.board_size.to_mm_f64()[0])
                        .unwrap_or(50.0);
                    cursor_x = ox + width_mm;
                    next.boards.push(BoardEntry {
                        id: id.clone(),
                        title: Some(slot_name),
                        prefix: Some(format!("B{}", idx + 1)),
                        board_id: Some(id.clone()),
                        project_path: None,
                        grounded: true,
                        initial_pose: TransformSpec::new(
                            [
                                Nm::from_mm_f64_rounded(ox).unwrap_or(Nm::ZERO),
                                Nm::ZERO,
                                Nm::ZERO,
                            ],
                            [Angle::ZERO; 3],
                        ),
                        thickness_override_nm: None,
                        substrate: BoardSubstrate::Rigid,
                        bend_angle_overrides_mdeg: BTreeMap::new(),
                    });
                }
            }
            next
        } else {
            let mut entries = Vec::with_capacity(workspace.order.len());
            let mut cursor_x = 0.0_f64;
            for (idx, id) in workspace.order.iter().enumerate() {
                let slot_name = workspace
                    .boards
                    .get(id)
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| id.clone());
                let width_mm = live_projects
                    .get(id)
                    .map(|p| p.board_size.to_mm_f64()[0])
                    .unwrap_or(50.0);
                let origin_x = Nm::from_mm_f64_rounded(cursor_x).unwrap_or(Nm::ZERO);
                cursor_x += width_mm + 18.0;
                entries.push(BoardEntry {
                    id: id.clone(),
                    title: Some(slot_name),
                    prefix: Some(format!("B{}", idx + 1)),
                    board_id: Some(id.clone()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [origin_x, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                });
            }
            AssemblySpec::new(active_engine.project().name.clone(), entries)
        };

        // 3. Map each placement (`occurrence_id` = `entry.id`) to its referenced workspace board
        //    (`board_id` via typed `BoardEntry::source_ref()`) and flag any missing/stale ref.
        let prev_revisions = self
            .loaded
            .as_ref()
            .map(|l| l.board_revisions.clone())
            .unwrap_or_default();
        let prev_dirty = self.loaded.as_ref().is_some_and(|l| l.dirty);
        let mut projects = BTreeMap::new();
        let mut drafts = BTreeMap::new();
        let mut board_revisions = BTreeMap::new();
        let mut board_statuses = BTreeMap::new();
        for entry in &spec.boards {
            let resolved_board_id = match entry.source_ref() {
                Some(sparksmith_assembly::BoardSourceRef::ContainerBoard { board_id }) => {
                    Some(board_id)
                }
                Some(sparksmith_assembly::BoardSourceRef::ExternalProject { board_id, .. }) => {
                    board_id
                }
                None => None,
            };
            if let Some(board_id) = resolved_board_id
                && let Some(proj) = live_projects.get(board_id)
            {
                let rev = live_revs
                    .get(board_id)
                    .cloned()
                    .unwrap_or_else(|| hash_project_revision(proj));
                projects.insert(entry.id.clone(), proj.clone());
                if let Some(dr) = live_drafts.get(board_id) {
                    drafts.insert(entry.id.clone(), dr.clone());
                }
                board_revisions.insert(entry.id.clone(), rev.clone());
                let status = if let Some(prev) = prev_revisions.get(&entry.id)
                    && prev_dirty
                    && prev != &rev
                {
                    BoardReferenceStatus::Stale {
                        expected: prev.clone(),
                        actual: rev,
                    }
                } else {
                    BoardReferenceStatus::Current { revision_hash: rev }
                };
                board_statuses.insert(entry.id.clone(), status);
            } else {
                let target_desc = resolved_board_id
                    .map(|b| format!("board '{b}'"))
                    .unwrap_or_else(|| "an undeclared board source".to_owned());
                board_statuses.insert(
                    entry.id.clone(),
                    BoardReferenceStatus::Missing {
                        reason: format!(
                            "Pinned placement '{}' ({target_desc}) is missing from the open project workspace.",
                            entry.id
                        ),
                    },
                );
            }
        }

        // Cache in-container mechanical entries for live 3D solid-mesh ERC.
        self.container_mechanical_entries = workspace
            .extra_entries
            .iter()
            .filter(|(k, _)| k.starts_with("mechanical/"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.container_mechanical_manifest = workspace
            .mechanical
            .iter()
            .map(|m| (m.id.clone(), m.path.clone()))
            .collect();

        // Solve only when every referenced board is loaded and the spec is valid;
        // surface any missing-board or solver error explicitly (never silently emit empty BOM).
        let (resolved, report, unified_bom, solve_error) = if spec.boards.is_empty() {
            (
                empty_resolved_assembly(),
                empty_check_report(),
                empty_unified_bom(),
                None,
            )
        } else if projects.len() != spec.boards.len() {
            (
                empty_resolved_assembly(),
                empty_check_report(),
                empty_unified_bom(),
                Some(
                    "One or more pinned boards referenced by this assembly are missing from the open workspace."
                        .into(),
                ),
            )
        } else {
            match self.solve_spec_with_state(&spec, &projects, None) {
                Ok((r, rep, bom)) => (r, rep, bom, None),
                Err(err) => (
                    empty_resolved_assembly(),
                    empty_check_report(),
                    empty_unified_bom(),
                    Some(err),
                ),
            }
        };

        let keep_dirty = workspace.structure_dirty && prev_dirty;
        self.error = None;
        self.loaded = Some(LoadedAssembly {
            path: None,
            dirty: keep_dirty,
            spec,
            projects,
            drafts,
            board_revisions,
            board_statuses,
            solve_error,
            resolved,
            report,
            unified_bom,
        });
        self.workspace_synced_key = Some((
            document_epoch,
            workspace.generation,
            active_engine.revision(),
            self.active_assembly_id.clone(),
        ));
    }

    /// Build the live [`AssemblySceneInput`] for `Job::Assembly` from the currently loaded
    /// assembly. Camera moves do NOT affect the fingerprint, so orbit/pan/zoom causes ZERO
    /// geometry rebuilds.
    pub fn build_scene_input(&self) -> Option<AssemblySceneInput> {
        let loaded = self.loaded.as_ref()?;
        if loaded.spec.boards.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        loaded.spec.name.hash(&mut hasher);
        ((self.explode_fraction * 1000.0).round() as i32).hash(&mut hasher);
        self.mechanical_mode.hash(&mut hasher);
        self.isolated_board.hash(&mut hasher);
        self.visibility.boards_and_components.hash(&mut hasher);
        self.visibility
            .harnesses_and_interconnects
            .hash(&mut hasher);

        let mut boards = Vec::with_capacity(loaded.spec.boards.len());
        for (idx, entry) in loaded.spec.boards.iter().enumerate() {
            let Some(proj) = loaded.projects.get(&entry.id) else {
                continue;
            };
            let Some(rb) = loaded.resolved.boards.get(&entry.id) else {
                continue;
            };
            let slug = entry.board_id.clone().unwrap_or_else(|| entry.id.clone());
            let rev_hash = loaded
                .board_revisions
                .get(&entry.id)
                .cloned()
                .unwrap_or_else(|| hash_project_revision(proj));
            let explode_distance_mm = (idx as f64) * 24.0;
            let explode_axis = [0.0, 0.0, 1.0];

            entry.id.hash(&mut hasher);
            slug.hash(&mut hasher);
            rev_hash.hash(&mut hasher);
            for row in &rb.transform.rotation {
                for v in row {
                    v.to_bits().hash(&mut hasher);
                }
            }
            for v in &rb.transform.translation {
                v.to_bits().hash(&mut hasher);
            }
            rb.effective_bends.len().hash(&mut hasher);
            for bend in &rb.effective_bends {
                bend.id.hash(&mut hasher);
                bend.axis_origin_nm[0].get().hash(&mut hasher);
                bend.axis_origin_nm[1].get().hash(&mut hasher);
                bend.axis_dir_mdeg.millidegrees().hash(&mut hasher);
                bend.bend_radius_nm.get().hash(&mut hasher);
                bend.bend_angle_mdeg.millidegrees().hash(&mut hasher);
            }

            boards.push(AssemblyBoardInput {
                id: entry.id.clone(),
                board_slug: slug,
                revision_hash: rev_hash,
                project: Arc::new(proj.clone()),
                transform: rb.transform,
                explode_axis,
                explode_distance_mm,
                effective_bends: rb.effective_bends.clone(),
            });
        }

        let mut interconnects: Vec<(String, AssemblyMeshPart)> = Vec::new();
        for ric in &loaded.report.resolved_interconnects {
            ric.id.hash(&mut hasher);
            ric.mesh_parts.len().hash(&mut hasher);
            for part in &ric.mesh_parts {
                part.name.hash(&mut hasher);
                part.positions_mm.len().hash(&mut hasher);
                interconnects.push((ric.id.clone(), part.clone()));
            }
        }
        // Include flex stiffeners too.
        let all_parts = collect_assembly_mesh_parts(
            &loaded.spec,
            &loaded.resolved,
            &loaded.report.resolved_interconnects,
        );
        if all_parts.len() > interconnects.len() {
            for part in all_parts.into_iter().skip(interconnects.len()) {
                part.name.hash(&mut hasher);
                interconnects.push(("stiffener".into(), part));
            }
        }

        let base_dir = loaded.path.as_deref().and_then(Path::parent);
        let mut mechanicals = Vec::with_capacity(loaded.resolved.mechanicals.len());
        for (idx, (id, mech)) in loaded.resolved.mechanicals.iter().enumerate() {
            id.hash(&mut hasher);
            mech.default_opacity.to_bits().hash(&mut hasher);
            for row in &mech.transform.rotation {
                for v in row {
                    v.to_bits().hash(&mut hasher);
                }
            }
            for v in &mech.transform.translation {
                v.to_bits().hash(&mut hasher);
            }
            let design_path = resolve_mechanical_design_path(mech.design_path.as_deref(), base_dir);
            if let Some(p) = &design_path {
                p.hash(&mut hasher);
                if let Ok(meta) = std::fs::metadata(p) {
                    meta.len().hash(&mut hasher);
                    if let Ok(t) = meta.modified()
                        && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
                    {
                        d.as_nanos().hash(&mut hasher);
                    }
                }
            }
            let inner_bounds_mm = mech.inner_bounds.map(|b| (b.min, b.max));
            mechanicals.push(AssemblyMechanicalInput {
                id: id.clone(),
                transform: mech.transform,
                default_opacity: mech.default_opacity,
                inner_bounds_mm,
                explode_axis: [0.0, 0.0, 1.0],
                explode_distance_mm: (boards.len() + idx) as f64 * 24.0 + 18.0,
                mesh: None,
                design_path,
            });
        }

        Some(AssemblySceneInput {
            fingerprint: hasher.finish(),
            boards,
            interconnects,
            mechanicals,
            display: AssemblyDisplayOptions {
                explode_fraction: self.explode_fraction.clamp(0.0, 1.0),
                mechanical_mode: self.mechanical_mode,
                isolated_board: self.isolated_board.clone(),
                hide_boards: !self.visibility.boards_and_components,
                hide_harnesses: !self.visibility.harnesses_and_interconnects,
            },
        })
    }

    /// Build the live 3D overlay (collision AABB wireframes + translate/rotate gizmo + snap guide).
    pub fn build_overlay(&self) -> AssemblyOverlay {
        let mut overlay = AssemblyOverlay::default();
        let Some(loaded) = &self.loaded else {
            return overlay;
        };
        let explode = f64::from(self.explode_fraction.clamp(0.0, 1.0));

        if self.show_collision_aabbs {
            for f in &loaded.report.findings {
                let is_collision = f.code.contains("collision")
                    || f.code.contains("clearance")
                    || f.code.contains("overlap")
                    || f.code.contains("bounds")
                    || f.code.contains("opening_blocked");
                if !is_collision {
                    continue;
                }
                let sev = match f.severity {
                    FindingSeverity::Error => CollisionSeverity::Error,
                    FindingSeverity::Warning => CollisionSeverity::Warning,
                };
                if let Some(at) = f.at_mm {
                    let half = 4.0;
                    overlay.collisions.push(CollisionBox {
                        min_mm: [
                            (at[0] - half) as f32,
                            (at[1] - half) as f32,
                            (at[2] - half) as f32,
                        ],
                        max_mm: [
                            (at[0] + half) as f32,
                            (at[1] + half) as f32,
                            (at[2] + half) as f32,
                        ],
                        severity: sev,
                        label: f.message.clone(),
                    });
                } else if f.boards.len() >= 2
                    && let (Some(a), Some(b)) = (
                        loaded.resolved.boards.get(&f.boards[0]),
                        loaded.resolved.boards.get(&f.boards[1]),
                    )
                {
                    let lo = [
                        a.substrate_aabb.min[0].max(b.substrate_aabb.min[0]),
                        a.substrate_aabb.min[1].max(b.substrate_aabb.min[1]),
                        a.substrate_aabb.min[2].max(b.substrate_aabb.min[2]),
                    ];
                    let hi = [
                        a.substrate_aabb.max[0].min(b.substrate_aabb.max[0]),
                        a.substrate_aabb.max[1].min(b.substrate_aabb.max[1]),
                        a.substrate_aabb.max[2].min(b.substrate_aabb.max[2]),
                    ];
                    let (min_mm, max_mm) = if lo[0] < hi[0] && lo[1] < hi[1] && lo[2] < hi[2] {
                        (
                            [lo[0] as f32, lo[1] as f32, lo[2] as f32],
                            [hi[0] as f32, hi[1] as f32, hi[2] as f32],
                        )
                    } else {
                        (
                            [
                                a.substrate_aabb.min[0] as f32,
                                a.substrate_aabb.min[1] as f32,
                                a.substrate_aabb.min[2] as f32,
                            ],
                            [
                                a.substrate_aabb.max[0] as f32,
                                a.substrate_aabb.max[1] as f32,
                                a.substrate_aabb.max[2] as f32,
                            ],
                        )
                    };
                    overlay.collisions.push(CollisionBox {
                        min_mm,
                        max_mm,
                        severity: sev,
                        label: f.message.clone(),
                    });
                }
            }
        }

        if self.gizmo_mode != GizmoMode::None
            && let Some(AssemblyMemberRef::Board(board_id)) = &self.selected_member
            && let Some((idx, _)) = loaded
                .spec
                .boards
                .iter()
                .enumerate()
                .find(|(_, b)| b.id == *board_id)
            && let Some(rb) = loaded.resolved.boards.get(board_id)
        {
            let mut center = rb.substrate_aabb.center();
            center[2] += (idx as f64) * 24.0 * explode;
            let span = (rb.substrate_aabb.max[0] - rb.substrate_aabb.min[0])
                .max(rb.substrate_aabb.max[1] - rb.substrate_aabb.min[1])
                .max(24.0);
            overlay.gizmo = Some(AssemblyGizmo {
                mode: self.gizmo_mode,
                origin_mm: [center[0] as f32, center[1] as f32, center[2] as f32],
                radius_mm: (span * 0.45).clamp(12.0, 42.0) as f32,
                active_axis: self.gizmo_active_axis,
                hovered_axis: self.gizmo_hovered_axis,
            });
        }

        overlay.snap_guide = self.snap_guide.clone();

        if self.visibility.dimensions
            && let Some(res) = &self.measure_result
        {
            let ea = body_explode_z(
                loaded,
                &res.pick_a.body_id,
                res.pick_a.is_mechanical,
                explode,
            );
            let eb = body_explode_z(
                loaded,
                &res.pick_b.body_id,
                res.pick_b.is_mechanical,
                explode,
            );
            overlay.measure = Some(MeasureDimension {
                from_mm: [
                    res.witness_a_mm[0] as f32,
                    res.witness_a_mm[1] as f32,
                    (res.witness_a_mm[2] + ea) as f32,
                ],
                to_mm: [
                    res.witness_b_mm[0] as f32,
                    res.witness_b_mm[1] as f32,
                    (res.witness_b_mm[2] + eb) as f32,
                ],
                label: res.pill_label(),
            });
        }

        let show_ports = self.show_ports || self.visibility.port_gizmos || self.mate_connect_mode;
        let show_plugs = self.visibility.mating_plug_envelopes;
        let show_keepouts = self.visibility.keepouts;
        if show_ports || show_plugs || show_keepouts {
            let refs: BTreeMap<String, &Project> = loaded
                .projects
                .iter()
                .map(|(k, v)| (k.clone(), v))
                .collect();
            let all_ports = loaded.resolved.all_resolved_ports(&loaded.spec, &refs);

            if show_ports {
                let port_a = self
                    .selected_port_a
                    .as_ref()
                    .and_then(|pr| loaded.resolved.resolve_port(pr, &refs).ok());
                for rp in &all_ports {
                    let mut origin = rp.origin_mm;
                    if let Some(bid) = rp.port_ref.board_id()
                        && let Some(idx) = loaded.spec.boards.iter().position(|b| b.id == bid)
                    {
                        origin[2] += (idx as f64) * 24.0 * explode;
                    }
                    let status = if self.selected_port_a.as_ref() == Some(&rp.port_ref) {
                        PortGizmoStatus::Selected
                    } else if let Some(pa) = &port_a {
                        if pa.port_ref.body_key() == rp.port_ref.body_key() {
                            PortGizmoStatus::Incompatible
                        } else if best_port_compatibility(&pa.local, &rp.local).0 {
                            PortGizmoStatus::Compatible
                        } else {
                            PortGizmoStatus::Incompatible
                        }
                    } else {
                        PortGizmoStatus::Neutral
                    };
                    overlay.ports.push(PortGizmo {
                        label: rp.port_ref.display_label(),
                        origin_mm: [origin[0] as f32, origin[1] as f32, origin[2] as f32],
                        mating_axis: [
                            rp.mating_axis[0] as f32,
                            rp.mating_axis[1] as f32,
                            rp.mating_axis[2] as f32,
                        ],
                        index_axis: [
                            rp.index_axis[0] as f32,
                            rp.index_axis[1] as f32,
                            rp.index_axis[2] as f32,
                        ],
                        radius_mm: 2.2,
                        status,
                    });
                }
            }

            if show_plugs {
                // Gather cached mechanical solid meshes (zero disk re-parse) for live red
                // interference highlighting on colliding mating plug envelopes.
                let base_dir = loaded.path.as_deref().and_then(Path::parent);
                let mut prepared_mechs: Vec<PreparedSolidMesh> = Vec::new();
                for lm in &loaded.spec.linked_mechanicals {
                    if let Some(sc_path) =
                        resolve_mechanical_design_path(lm.design_path.as_deref(), base_dir)
                        && let Some(design) = self.mechanical_cache.peek(&sc_path, None)
                    {
                        let to_asm = loaded
                            .resolved
                            .mechanicals
                            .get(&lm.id)
                            .map_or(Transform3::IDENTITY, |rm| rm.transform);
                        for m in design.to_assembly_solid_meshes(&lm.id, &to_asm) {
                            let prep = PreparedSolidMesh::build(&m);
                            if prep.triangle_count() > 0 {
                                prepared_mechs.push(prep);
                            }
                        }
                    }
                }
                let mut occupied_ports: std::collections::BTreeSet<PortRef> =
                    std::collections::BTreeSet::new();
                for m in &loaded.spec.mates {
                    if !m.suppressed {
                        occupied_ports.insert(m.port_a.clone());
                        occupied_ports.insert(m.port_b.clone());
                    }
                }
                for c in &loaded.spec.connections {
                    match c {
                        AssemblyConnection::FlexInterconnect { port_a, port_b, .. }
                        | AssemblyConnection::DirectMate { port_a, port_b, .. } => {
                            occupied_ports.insert(port_a.clone());
                            occupied_ports.insert(port_b.clone());
                        }
                        AssemblyConnection::CableHarness { wires, .. } => {
                            for w in wires {
                                occupied_ports.insert(w.from_port.clone());
                                occupied_ports.insert(w.to_port.clone());
                            }
                        }
                    }
                }
                for rp in &all_ports {
                    if !matches!(rp.port_ref, PortRef::Component { .. })
                        || occupied_ports.contains(&rp.port_ref)
                        || !is_external_mating_port(rp.local.external, &rp.local.interface)
                    {
                        continue;
                    }
                    let Some(plug) = derive_mating_plug_envelope(
                        &rp.local.interface,
                        rp.local.keepout,
                        &rp.local.name,
                    ) else {
                        continue;
                    };
                    let mut origin = rp.origin_mm;
                    if let Some(bid) = rp.port_ref.board_id()
                        && let Some(idx) = loaded.spec.boards.iter().position(|b| b.id == bid)
                    {
                        origin[2] += (idx as f64) * 24.0 * explode;
                    }
                    let colliding = prepared_mechs.iter().any(|mesh| {
                        mesh.intersect_oriented_box(
                            rp.origin_mm,
                            rp.index_axis,
                            rp.normal_axis,
                            rp.mating_axis,
                            &plug.local_box,
                            FLUSH_TOL_MM,
                        )
                        .is_some()
                    }) || loaded.report.findings.iter().any(|f| {
                        f.code == "assembly.mating_plug_enclosure_collision"
                            && f.message.contains(&rp.local.name)
                            && rp
                                .port_ref
                                .designator()
                                .is_none_or(|d| f.message.contains(d))
                    });
                    let corners =
                        plug.world_corners(origin, rp.index_axis, rp.normal_axis, rp.mating_axis);
                    let sweep_end = [
                        (origin[0] + rp.mating_axis[0] * plug.reach_mm) as f32,
                        (origin[1] + rp.mating_axis[1] * plug.reach_mm) as f32,
                        (origin[2] + rp.mating_axis[2] * plug.reach_mm) as f32,
                    ];
                    overlay.mating_plugs.push(MatingPlugOverlay {
                        label: format!("{} ({})", rp.port_ref.display_label(), plug.family_label),
                        corners_mm: corners.map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]),
                        sweep_from_mm: [origin[0] as f32, origin[1] as f32, origin[2] as f32],
                        sweep_to_mm: sweep_end,
                        colliding,
                    });
                }
            }

            if show_keepouts {
                for rp in &all_ports {
                    let Some(ko) = rp.local.keepout else {
                        continue;
                    };
                    let hx = ko.aperture_mm[0] * 0.5;
                    let hy = ko.aperture_mm[1] * 0.5;
                    if hx <= 0.05 || hy <= 0.05 || ko.reach_mm <= 0.3 {
                        continue;
                    }
                    let mut origin = rp.origin_mm;
                    if let Some(bid) = rp.port_ref.board_id()
                        && let Some(idx) = loaded.spec.boards.iter().position(|b| b.id == bid)
                    {
                        origin[2] += (idx as f64) * 24.0 * explode;
                    }
                    let env = sparksmith_assembly::MatingPlugEnvelope {
                        family_label: String::new(),
                        local_box: Aabb3 {
                            min: [-hx, -hy, 0.25],
                            max: [hx, hy, ko.reach_mm],
                        },
                        width_mm: ko.aperture_mm[0],
                        height_mm: ko.aperture_mm[1],
                        reach_mm: ko.reach_mm,
                    };
                    let corners =
                        env.world_corners(origin, rp.index_axis, rp.normal_axis, rp.mating_axis);
                    overlay.keepouts.push(KeepoutOverlay {
                        corners_mm: corners.map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]),
                    });
                }
            }
        }
        overlay
    }

    /// Apply an interactive gizmo translation (mm) or rotation (deg) delta to `board_id`,
    /// keeping `KeptBoard` caches warm (transform-only repack).
    ///
    /// Refuses fail-closed if `board_id` is currently positioned by a parametric
    /// [`AssemblyMate`] — the user must click **Detach mate** first so a
    /// rotated mated board can never be silently un-mated or have its rotation zeroed.
    #[cfg(test)]
    pub fn apply_gizmo_delta(
        &mut self,
        board_id: &str,
        axis: GizmoAxis,
        delta: f64,
    ) -> Result<(), String> {
        self.apply_gizmo_delta_inner(board_id, axis, delta, true)
    }

    fn apply_gizmo_delta_inner(
        &mut self,
        board_id: &str,
        axis: GizmoAxis,
        delta: f64,
        record_undo: bool,
    ) -> Result<(), String> {
        if !delta.is_finite() || delta.abs() < 1e-6 {
            return Ok(());
        }
        let Some(loaded) = &self.loaded else {
            return Err("No active assembly".into());
        };
        let entry = loaded
            .spec
            .board(board_id)
            .ok_or_else(|| format!("Board '{board_id}' not found"))?;
        let _rb = loaded
            .resolved
            .boards
            .get(board_id)
            .ok_or_else(|| format!("Board '{board_id}' transform unresolved"))?;

        if board_is_mated(&loaded.spec, board_id) {
            return Err(format!(
                "Board '{board_id}' is positioned by a parametric mate. Click 'Detach mate' first to convert it to a grounded explicit pose before moving or rotating with the gizmo."
            ));
        }

        let mut origin_mm = [
            entry.initial_pose.origin_nm[0].to_mm_f64(),
            entry.initial_pose.origin_nm[1].to_mm_f64(),
            entry.initial_pose.origin_nm[2].to_mm_f64(),
        ];
        let mut rot_deg = [
            entry.initial_pose.rotation_mdeg[0].to_degrees_f64(),
            entry.initial_pose.rotation_mdeg[1].to_degrees_f64(),
            entry.initial_pose.rotation_mdeg[2].to_degrees_f64(),
        ];
        let grounded = entry.grounded;

        let axis_idx = match axis {
            GizmoAxis::X => 0,
            GizmoAxis::Y => 1,
            GizmoAxis::Z => 2,
        };
        match self.gizmo_mode {
            GizmoMode::Translate => {
                origin_mm[axis_idx] += delta;
            }
            GizmoMode::Rotate => {
                rot_deg[axis_idx] = (rot_deg[axis_idx] + delta).rem_euclid(360.0);
            }
            GizmoMode::None => return Ok(()),
        }

        let pose = TransformSpec::new(
            [
                Nm::from_mm_f64_rounded(origin_mm[0]).map_err(|e| e.to_string())?,
                Nm::from_mm_f64_rounded(origin_mm[1]).map_err(|e| e.to_string())?,
                Nm::from_mm_f64_rounded(origin_mm[2]).map_err(|e| e.to_string())?,
            ],
            [
                Angle::from_degrees_f64_rounded(rot_deg[0]).map_err(|e| e.to_string())?,
                Angle::from_degrees_f64_rounded(rot_deg[1]).map_err(|e| e.to_string())?,
                Angle::from_degrees_f64_rounded(rot_deg[2]).map_err(|e| e.to_string())?,
            ],
        );
        self.apply_board_pose_inner(board_id, grounded, pose, record_undo)?;
        self.update_connector_snap_preview(board_id);
        Ok(())
    }

    /// Update `snap_guide` if the moved board has a connector close to a sibling board's connector.
    fn update_connector_snap_preview(&mut self, board_id: &str) {
        self.snap_guide = self
            .find_nearest_connector_pair(board_id)
            .filter(|cand| cand.distance_mm <= 18.0)
            .map(|cand| SnapGuide {
                from_mm: [
                    cand.child_pos_mm[0] as f32,
                    cand.child_pos_mm[1] as f32,
                    cand.child_pos_mm[2] as f32,
                ],
                to_mm: [
                    cand.parent_pos_mm[0] as f32,
                    cand.parent_pos_mm[1] as f32,
                    cand.parent_pos_mm[2] as f32,
                ],
                label: format!(
                    "{}.{} ↔ {}.{} ({:.1} mm)",
                    cand.child_board,
                    cand.child_connector,
                    cand.parent_board,
                    cand.parent_connector,
                    cand.distance_mm
                ),
            });
    }

    fn find_nearest_connector_pair(&self, board_id: &str) -> Option<ConnectorSnapCandidate> {
        let loaded = self.loaded.as_ref()?;
        let child_proj = loaded.projects.get(board_id)?;
        let child_rb = loaded.resolved.boards.get(board_id)?;
        let child_conns = board_connector_designators(Some(child_proj));

        let mut best: Option<ConnectorSnapCandidate> = None;
        for other in &loaded.spec.boards {
            if other.id == board_id {
                continue;
            }
            let Some(parent_proj) = loaded.projects.get(&other.id) else {
                continue;
            };
            let Some(parent_rb) = loaded.resolved.boards.get(&other.id) else {
                continue;
            };
            let parent_conns = board_connector_designators(Some(parent_proj));
            for cc in &child_conns {
                let Some(c_local) = connector_origin_mm(child_proj, cc) else {
                    continue;
                };
                let c_world = child_rb.transform.apply(c_local);
                for pc in &parent_conns {
                    let Some(p_local) = connector_origin_mm(parent_proj, pc) else {
                        continue;
                    };
                    let p_world = parent_rb.transform.apply(p_local);
                    let dx = c_world[0] - p_world[0];
                    let dy = c_world[1] - p_world[1];
                    let dz = c_world[2] - p_world[2];
                    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                    if best.as_ref().is_none_or(|b| dist < b.distance_mm) {
                        best = Some(ConnectorSnapCandidate {
                            parent_board: other.id.clone(),
                            parent_connector: pc.clone(),
                            parent_pos_mm: p_world,
                            child_board: board_id.to_owned(),
                            child_connector: cc.clone(),
                            child_pos_mm: c_world,
                            distance_mm: dist,
                        });
                    }
                }
            }
        }
        best
    }

    /// Snap the selected board's nearest connector to its sibling board's connector via a
    /// parametric port-to-port `AssemblyMate`.
    pub fn snap_selected_board_connectors(&mut self) -> Result<String, String> {
        let board_id = match &self.selected_member {
            Some(AssemblyMemberRef::Board(id)) => id.clone(),
            _ => return Err("Select a board in the 3D Assembly first to snap connectors.".into()),
        };
        let cand = self.find_nearest_connector_pair(&board_id).ok_or_else(|| {
            format!("No mating connector pair found for board '{board_id}' against sibling boards.")
        })?;
        let mate_id = self.loaded.as_ref().map_or_else(
            || "snap-mate-1".to_owned(),
            |l| l.spec.next_mate_id("snap-mate-"),
        );
        let mate = AssemblyMate {
            id: mate_id,
            port_a: PortRef::component(
                cand.parent_board.clone(),
                cand.parent_connector.clone(),
                "mating",
            ),
            port_b: PortRef::component(
                cand.child_board.clone(),
                cand.child_connector.clone(),
                "mating",
            ),
            kind: MateKind::Rigid,
            clocking_mdeg: Angle::ZERO,
            offset_nm: Nm::ZERO,
            suppressed: false,
        };
        self.add_board_mate(&board_id, mate)?;
        self.snap_guide = None;
        let msg = format!(
            "Snapped {}.{} ↔ {}.{} (Rigid port mate)",
            cand.child_board, cand.child_connector, cand.parent_board, cand.parent_connector
        );
        self.status_note = Some(msg.clone());
        Ok(msg)
    }

    /// Build the ribbon definition for `Workspace::Assembly`.
    pub fn ribbon(&self) -> Ribbon {
        let tabs = vec![
            RibbonTab {
                id: "asm-boards",
                label: "Boards & Mates",
                active: self.tab == AssemblyTab::BoardsMates,
            },
            RibbonTab {
                id: "asm-erc",
                label: "ERC & Netlist",
                active: self.tab == AssemblyTab::Erc3d,
            },
            RibbonTab {
                id: "asm-interconnects",
                label: "Interconnects",
                active: self.tab == AssemblyTab::Interconnects,
            },
            RibbonTab {
                id: "asm-bom",
                label: "BOM & Sync",
                active: self.tab == AssemblyTab::BomPanel,
            },
        ];
        let has_board_selected = matches!(self.selected_member, Some(AssemblyMemberRef::Board(_)));
        let selected_board_is_mated =
            if let Some(AssemblyMemberRef::Board(occ_id)) = &self.selected_member {
                self.loaded
                    .as_ref()
                    .is_some_and(|l| board_is_mated(&l.spec, occ_id))
            } else {
                false
            };
        let groups = vec![
            RibbonGroup {
                label: "Transform",
                tools: vec![
                    RibbonTool::new("asm-select", "select", "Select")
                        .selected(self.gizmo_mode == GizmoMode::None)
                        .tip("Pick boards, interconnects, and mechanical shells"),
                    RibbonTool::new("asm-translate", "move", "Move")
                        .selected(self.gizmo_mode == GizmoMode::Translate)
                        .enabled(has_board_selected)
                        .tip("Drag selected board along X/Y/Z (detach mate first if mated)"),
                    RibbonTool::new("asm-rotate", "rotate", "Rotate")
                        .selected(self.gizmo_mode == GizmoMode::Rotate)
                        .enabled(has_board_selected)
                        .tip("Rotate selected board around X/Y/Z (detach mate first if mated)"),
                    RibbonTool::new("asm-snap", "component", "Snap")
                        .enabled(has_board_selected)
                        .tip("Snap selected board to nearest sibling connector pair"),
                    RibbonTool::new("asm-detach-mate", "move", "Detach Mate")
                        .enabled(selected_board_is_mated)
                        .tip("Convert mated board to explicit placement preserving its 3D transform"),
                    RibbonTool::new("asm-undo", "undo", "Undo")
                        .enabled(self.can_undo())
                        .tip("Undo last assembly edit"),
                    RibbonTool::new("asm-redo", "redo", "Redo")
                        .enabled(self.can_redo())
                        .tip("Redo undone assembly edit"),
                ],
            },
            RibbonGroup {
                label: "Inspect",
                tools: vec![
                    RibbonTool::new("asm-measure", "dimension", "Measure")
                        .selected(self.measure_mode)
                        .tip("Measure 3D distance + ΔX/ΔY/ΔZ and convert to a driving mate (D)"),
                    RibbonTool::new("asm-xray", "plane", self.mechanical_mode.label())
                        .selected(self.mechanical_mode != MechanicalDisplayMode::Hidden)
                        .tip("Cycle linked enclosure shells: Hidden → X-Ray → Solid"),
                    RibbonTool::new("asm-aabb", "sketch", "Collisions")
                        .selected(self.show_collision_aabbs)
                        .tip("Toggle live 3D collision & clearance AABB wireframes"),
                    RibbonTool::new("asm-isolate", "component", "Isolate")
                        .selected(self.isolated_board.is_some())
                        .enabled(has_board_selected || self.isolated_board.is_some())
                        .tip("Isolate selected board by dimming sibling boards"),
                    RibbonTool::new("asm-fit", "fit", "Fit")
                        .tip("Frame the entire 3D assembly"),
                ],
            },
            RibbonGroup {
                label: "Publish",
                tools: vec![
                    RibbonTool::new("asm-edit-board", "plane", "Edit Board")
                        .enabled(has_board_selected)
                        .tip("Return to the selected child board's PCB workspace"),
                    RibbonTool::new("asm-sync-hub", "component", "Sync Hub")
                        .enabled(!self.hub_sync_busy && self.loaded.is_some())
                        .tip("1-click holistic Hub sync: changed boards, .glb, rolled-up BOM & 3D notes"),
                ],
            },
        ];
        Ribbon {
            tabs,
            groups,
            notice: None,
        }
    }

    /// Handle a ribbon tab click in `Workspace::Assembly`.
    pub fn on_ribbon_tab(&mut self, tab: &str) {
        match tab {
            "asm-boards" => self.tab = AssemblyTab::BoardsMates,
            "asm-erc" => self.tab = AssemblyTab::Erc3d,
            "asm-interconnects" => self.tab = AssemblyTab::Interconnects,
            "asm-bom" => self.tab = AssemblyTab::BomPanel,
            _ => {}
        }
    }

    /// Handle a ribbon tool click in `Workspace::Assembly`.
    pub fn on_ribbon_tool(&mut self, tool: &str) {
        match tool {
            "asm-select" => {
                self.gizmo_mode = GizmoMode::None;
                self.gizmo_active_axis = None;
            }
            "asm-translate" => {
                self.gizmo_mode = if self.gizmo_mode == GizmoMode::Translate {
                    GizmoMode::None
                } else {
                    GizmoMode::Translate
                };
            }
            "asm-rotate" => {
                self.gizmo_mode = if self.gizmo_mode == GizmoMode::Rotate {
                    GizmoMode::None
                } else {
                    GizmoMode::Rotate
                };
            }
            "asm-snap" => {
                if let Err(e) = self.snap_selected_board_connectors() {
                    self.error = Some(e);
                }
            }
            "asm-detach-mate" => {
                if let Some(AssemblyMemberRef::Board(occ_id)) = self.selected_member.clone()
                    && let Err(e) = self.detach_board_mate(&occ_id)
                {
                    self.error = Some(e);
                }
            }
            "asm-undo" => {
                if let Err(e) = self.undo() {
                    self.error = Some(e);
                }
            }
            "asm-redo" => {
                if let Err(e) = self.redo() {
                    self.error = Some(e);
                }
            }
            "asm-measure" => {
                self.toggle_measure_mode();
            }
            "asm-xray" => {
                self.cycle_mechanical_mode();
            }
            "asm-aabb" => {
                self.show_collision_aabbs = !self.show_collision_aabbs;
            }
            "asm-isolate" => {
                if self.isolated_board.is_some() {
                    self.isolated_board = None;
                } else if let Some(AssemblyMemberRef::Board(id)) = &self.selected_member {
                    self.isolated_board = Some(id.clone());
                }
            }
            "asm-fit" => {
                self.pending_actions.push(AssemblyUiAction::FitCamera);
            }
            "asm-edit-board" => {
                if let Some(AssemblyMemberRef::Board(occ_id)) = &self.selected_member {
                    match self
                        .loaded
                        .as_ref()
                        .ok_or_else(|| "No active assembly".to_owned())
                        .and_then(|l| l.resolve_occurrence_board_id(occ_id))
                    {
                        Ok(board_id) => {
                            self.pending_actions
                                .push(AssemblyUiAction::ReturnToBoard(board_id));
                        }
                        Err(err) => {
                            self.error = Some(err);
                        }
                    }
                }
            }
            "asm-sync-hub" => {
                self.pending_actions
                    .push(AssemblyUiAction::TriggerHolisticHubSync);
            }
            _ => {}
        }
    }
}

struct ConnectorSnapCandidate {
    parent_board: String,
    parent_connector: String,
    parent_pos_mm: [f64; 3],
    child_board: String,
    child_connector: String,
    child_pos_mm: [f64; 3],
    distance_mm: f64,
}

fn connector_origin_mm(project: &Project, designator: &str) -> Option<[f64; 3]> {
    let inst = project
        .instances
        .iter()
        .find(|i| i.designator == designator)?;
    let pl = project.placements.iter().find(|p| p.instance == inst.id)?;
    let xy = pl.position_mm();
    Some([xy[0], xy[1], 0.0])
}

/// Render the full live interactive `Workspace::Assembly` surface (3D Assembly Viewport on
/// the left + docked Inspector card on the right with Explode, X-Ray, Collisions, Gizmos,
/// Cross-Board Netlist & ERC Inspector, 3D Hub `ProjectNote` pins, and 1-click Hub Sync).
pub fn assembly_workspace_canvas_ui(
    ui: &mut egui::Ui,
    state: &mut AssemblyInspectorState,
    scene: &mut SceneController,
) {
    let ctx = ui.ctx().clone();
    state.poll_pickers();
    let total = ui.max_rect();
    let inspector_w = (total.width() * 0.31).clamp(320.0, 440.0);
    let viewport_rect = egui::Rect::from_min_max(
        total.min,
        egui::pos2(
            (total.right() - inspector_w - 8.0).max(total.left() + 200.0),
            total.bottom(),
        ),
    );
    let inspector_rect = egui::Rect::from_min_max(
        egui::pos2(viewport_rect.right() + 8.0, total.top()),
        total.max,
    );

    // 1. Live 3D Assembly Viewport
    ui.scope_builder(egui::UiBuilder::new().max_rect(viewport_rect), |ui| {
        ui.set_clip_rect(viewport_rect);
        let overlay = state.build_overlay();
        scene.viewport.set_assembly_overlay(Some(&overlay));
        scene
            .viewport
            .set_follow_net_glow_preset(state.follow_net_glow);
        if let Some(net_idx) = state.selected_cross_net_idx
            && let Some(loaded) = &state.loaded
        {
            scene.highlight_assembly_net(
                &loaded.report.net_graph,
                net_idx,
                state.selected_net_pick_id,
                state.follow_net_xray,
            );
        } else {
            scene.highlight_assembly_member(state.selected_member.as_ref());
        }

        // Escape cancels active measurement picks (or exits Measure mode).
        if state.measure_mode && crate::keys::pressed(ui.ctx(), "asm.measure-cancel") {
            state.cancel_measure();
        }

        // Handle interactive screen-space gizmo dragging before normal viewport click.
        let gizmo_consumed = handle_gizmo_drag(ui, state, scene, &overlay);
        let measure_consumed = if !gizmo_consumed && state.measure_mode {
            handle_measure_interaction(ui, state, scene)
        } else {
            scene.viewport.set_hover(None);
            false
        };
        let port_consumed = if !gizmo_consumed
            && !measure_consumed
            && (state.show_ports || state.mate_connect_mode)
        {
            handle_port_gizmo_interaction(ui, state, scene)
        } else {
            state.hovered_port = None;
            false
        };

        let pick = scene.viewport.show(ui, crate::viewport::NavCaps::BOARD);
        if !gizmo_consumed
            && !measure_consumed
            && !port_consumed
            && let Some(picked) = pick
        {
            if let Some(pick_id) = picked {
                let resolved_net = state
                    .loaded
                    .as_ref()
                    .and_then(|l| scene.resolve_assembly_cross_net(pick_id, &l.report.net_graph));
                state.selected_member = scene.assembly_member(pick_id);
                if let Some(net_idx) = resolved_net {
                    state.select_cross_board_net(Some(net_idx), Some(pick_id));
                } else {
                    state.select_cross_board_net(None, None);
                }
            } else {
                state.selected_member = None;
                state.select_cross_board_net(None, None);
            }
        }

        // Render projected 3D Hub `ProjectNote` pins cleanly over the 3D viewport.
        if state.show_3d_notes && !state.hub_notes.is_empty() {
            paint_3d_note_pins(ui, state, scene);
        }

        // Render projected midpoint pill for active 3D Measure readout.
        if let Some(measure) = &overlay.measure {
            paint_measure_midpoint_pill(ui, scene, measure);
        }

        // Top-left compact status, selected-member, & live Cross-Board Net HUD pills.
        let hud_rect = egui::Rect::from_min_size(
            viewport_rect.min + egui::vec2(12.0, 12.0),
            egui::vec2((viewport_rect.width() - 24.0).max(120.0), 68.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(hud_rect), |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(loaded) = &state.loaded {
                    let stale_count = loaded.missing_or_stale_boards().len();
                    let solve_err = usize::from(loaded.solve_error.is_some());
                    let err_count = loaded.report.errors().count() + stale_count + solve_err;
                    let warn_count = loaded.report.warnings().count();
                    let (lvl, text) = verification_pill_status(
                        loaded.spec.boards.len(),
                        err_count,
                        warn_count,
                        loaded.report.passed() && stale_count == 0 && solve_err == 0,
                        loaded.dirty,
                    );
                    toast::state_chip(ui, lvl, &text);
                }
                if let Some(net_idx) = state.selected_cross_net_idx
                    && let Some(cross_net) = state
                        .loaded
                        .as_ref()
                        .and_then(|l| l.report.net_graph.nets.get(net_idx))
                {
                    let unique_boards: std::collections::BTreeSet<&str> = cross_net
                        .members
                        .iter()
                        .map(|m| m.board_id.as_str())
                        .collect();
                    let aliases: std::collections::BTreeSet<&str> = cross_net
                        .members
                        .iter()
                        .map(|m| m.net_name.as_str())
                        .collect();
                    let alias_suffix = if aliases.len() > 1 {
                        format!(" · {}", aliases.into_iter().collect::<Vec<_>>().join(" ↔ "))
                    } else {
                        String::new()
                    };
                    let pill_text = format!(
                        "Net: {} ({} board{}{})",
                        cross_net.canonical_name,
                        unique_boards.len(),
                        if unique_boards.len() == 1 { "" } else { "s" },
                        alias_suffix
                    );
                    let resp = toast::pill(ui, Some(Level::Info), &pill_text);
                    if resp.closed {
                        state.select_cross_board_net(None, None);
                    }
                    let xray_style = if state.follow_net_xray {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    if ui_kit::button(ui, "Follow-the-Net X-Ray", xray_style).clicked() {
                        state.follow_net_xray = !state.follow_net_xray;
                    }
                } else if let Some(member) = &state.selected_member {
                    let label = format!("Selected: {}", member.node_key());
                    toast::state_chip(ui, None, &label);
                }
                if let Some(iso) = &state.isolated_board {
                    let resp = toast::pill(ui, Some(Level::Info), &format!("Isolated: {iso}"));
                    if resp.closed {
                        state.isolated_board = None;
                    }
                }
                if let Some(stage) = &state.hub_sync_stage {
                    toast::status_chip(ui, None, stage);
                }
            });
            if state.mate_connect_mode
                && let Some(hovered_ref) = state.hovered_port.as_ref()
                && let Some(selected_a) = state.selected_port_a.as_ref()
                && hovered_ref != selected_a
                && let Some(loaded) = &state.loaded
            {
                let refs: BTreeMap<String, &Project> = loaded
                    .projects
                    .iter()
                    .map(|(k, v)| (k.clone(), v))
                    .collect();
                if let (Ok(pa), Ok(pb)) = (
                    loaded.resolved.resolve_port(selected_a, &refs),
                    loaded.resolved.resolve_port(hovered_ref, &refs),
                ) {
                    let (ok, issues) = best_port_compatibility(&pa.local, &pb.local);
                    if ok {
                        toast::state_chip(
                            ui,
                            Some(Level::Ok),
                            &format!(
                                "Compatible: {} ↔ {}",
                                selected_a.display_label(),
                                hovered_ref.display_label()
                            ),
                        );
                    } else if let Some(first) = issues.first() {
                        toast::state_chip(
                            ui,
                            Some(Level::Warning),
                            &format!("{}: {}", hovered_ref.display_label(), first.message),
                        );
                    }
                }
            }
        });
    });

    // 2. Right docked Assembly Inspector card
    crate::shell::column_card(
        &ctx,
        "assembly-inspector-dock",
        inspector_rect,
        crate::shell::COLUMN_CARD_INSET,
        |ui| {
            render_assembly_dock_inspector(&ctx, ui, state);
        },
    );
}

fn handle_gizmo_drag(
    ui: &egui::Ui,
    state: &mut AssemblyInspectorState,
    scene: &SceneController,
    overlay: &AssemblyOverlay,
) -> bool {
    let Some(gizmo) = overlay.gizmo.as_ref().filter(|g| g.mode != GizmoMode::None) else {
        state.gizmo_active_axis = None;
        state.gizmo_hovered_axis = None;
        state.gizmo_drag_prev = None;
        return false;
    };
    let Some(AssemblyMemberRef::Board(board_id)) = state.selected_member.clone() else {
        return false;
    };
    let origin = [
        f64::from(gizmo.origin_mm[0]),
        f64::from(gizmo.origin_mm[1]),
        f64::from(gizmo.origin_mm[2]),
    ];
    let Some(origin_px) = scene.viewport.project_world_to_screen(origin) else {
        return false;
    };
    let (pointer_pos, primary_down, primary_pressed) = ui.input(|i| {
        (
            i.pointer.hover_pos(),
            i.pointer.primary_down(),
            i.pointer.primary_pressed(),
        )
    });

    // Project each axis tip to screen space to hit-test and measure drag along axis.
    let mut axis_tips: [(GizmoAxis, Option<egui::Pos2>); 3] = [
        (GizmoAxis::X, None),
        (GizmoAxis::Y, None),
        (GizmoAxis::Z, None),
    ];
    for (axis, tip_slot) in &mut axis_tips {
        let u = axis.unit();
        let tip = [
            origin[0] + f64::from(u[0] * gizmo.radius_mm),
            origin[1] + f64::from(u[1] * gizmo.radius_mm),
            origin[2] + f64::from(u[2] * gizmo.radius_mm),
        ];
        *tip_slot = scene.viewport.project_world_to_screen(tip);
    }

    // Hover test against axis segments.
    state.gizmo_hovered_axis = pointer_pos.and_then(|p| {
        let mut best: Option<(GizmoAxis, f32)> = None;
        for (axis, tip_opt) in axis_tips {
            let Some(tip) = tip_opt else {
                continue;
            };
            let dist = dist_point_to_segment(p, origin_px, tip);
            if dist <= 12.0 && best.is_none_or(|(_, bd)| dist < bd) {
                best = Some((axis, dist));
            }
        }
        best.map(|(a, _)| a)
    });

    if primary_pressed && let Some(axis) = state.gizmo_hovered_axis {
        state.gizmo_active_axis = Some(axis);
        state.gizmo_drag_prev = pointer_pos;
        state.gizmo_drag_undo_recorded = false;
        return true;
    }

    if primary_down
        && let Some(active) = state.gizmo_active_axis
        && let (Some(prev), Some(curr)) = (state.gizmo_drag_prev, pointer_pos)
    {
        let screen_delta = curr - prev;
        state.gizmo_drag_prev = Some(curr);
        if screen_delta.length_sq() > 0.25 {
            let tip_opt = axis_tips
                .iter()
                .find(|(a, _)| *a == active)
                .and_then(|(_, p)| *p);
            if let Some(tip) = tip_opt {
                let axis_vec = tip - origin_px;
                let axis_len = axis_vec.length().max(1.0);
                let proj_px = screen_delta.dot(axis_vec / axis_len);
                let delta = match gizmo.mode {
                    GizmoMode::Translate => {
                        f64::from(proj_px) * (f64::from(gizmo.radius_mm) / f64::from(axis_len))
                    }
                    GizmoMode::Rotate => f64::from(proj_px) * 0.5,
                    GizmoMode::None => 0.0,
                };
                let record_undo = !state.gizmo_drag_undo_recorded;
                match state.apply_gizmo_delta_inner(&board_id, active, delta, record_undo) {
                    Ok(()) => {
                        state.gizmo_drag_undo_recorded = true;
                    }
                    Err(e) => {
                        state.error = Some(e);
                        state.gizmo_active_axis = None;
                        state.gizmo_drag_prev = None;
                    }
                }
            }
        }
        return true;
    }

    if !primary_down {
        state.gizmo_active_axis = None;
        state.gizmo_drag_prev = None;
        state.gizmo_drag_undo_recorded = false;
    }
    false
}

fn dist_point_to_segment(p: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_sq();
    if len_sq < 1e-4 {
        return (p - a).length();
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    let proj = a + ab * t;
    (p - proj).length()
}

fn paint_3d_note_pins(ui: &mut egui::Ui, state: &AssemblyInspectorState, scene: &SceneController) {
    let Some(loaded) = &state.loaded else {
        return;
    };
    let explode = f64::from(state.explode_fraction.clamp(0.0, 1.0));
    let t = sparksmith_ui::theme::Tokens::get();
    for (idx, pin) in state.hub_notes.iter().enumerate() {
        if let (Some(pin_asm), Some(active_asm)) = (&pin.assembly_id, &state.active_assembly_id)
            && pin_asm != active_asm
        {
            continue;
        }
        if let (Some(pin_rev), Some(active_rev)) = (pin.assembly_rev, state.last_hub_assembly_rev)
            && pin_rev != active_rev
        {
            continue;
        }
        let world_mm = resolve_note_world_mm(loaded, pin, explode);
        let Some(pos) = scene.viewport.project_world_to_screen(world_mm) else {
            continue;
        };
        let badge_rect = egui::Rect::from_center_size(pos, egui::vec2(22.0, 22.0));
        let fill = if pin.resolved { t.text_dim } else { t.accent };
        ui.painter().circle_filled(pos, 10.0, fill);
        ui.painter()
            .circle_stroke(pos, 10.0, egui::Stroke::new(1.5, t.toolbar));
        ui.painter().text(
            pos,
            egui::Align2::CENTER_CENTER,
            format!("{}", idx + 1),
            egui::FontId::proportional(t.font_small),
            t.toolbar,
        );
        let resp = ui.interact(
            badge_rect,
            ui.scope_id().with(("asm-note-pin", pin.note_id, idx)),
            egui::Sense::hover(),
        );
        resp.on_hover_text(format!(
            "#{}: {} ({})\n{}",
            idx + 1,
            pin.node_key,
            pin.author,
            pin.body
        ));
    }
}

fn resolve_note_world_mm(loaded: &LoadedAssembly, pin: &AssemblyNotePin, explode: f64) -> [f64; 3] {
    if let Some(board_id) = pin.node_key.strip_prefix("pcb__")
        && let Some((idx, _)) = loaded
            .spec
            .boards
            .iter()
            .enumerate()
            .find(|(_, b)| b.id == board_id)
        && let Some(rb) = loaded.resolved.boards.get(board_id)
    {
        let mut p = rb.transform.apply(pin.local_pos_mm);
        p[2] += (idx as f64) * 24.0 * explode;
        return p;
    }
    if let Some(mech_id) = pin.node_key.strip_prefix("mech__")
        && let Some(rm) = loaded.resolved.mechanicals.get(mech_id)
    {
        return rm.transform.apply(pin.local_pos_mm);
    }
    pin.local_pos_mm
}

fn render_assembly_dock_inspector(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut AssemblyInspectorState,
) {
    if let Some(err) = &state.error {
        kit::refusal_wrapped(ui, err);
    }
    if let Some(warn) = &state.hub_sync_warning {
        kit::warning_row(ui, warn);
    }
    if let Some(note) = &state.status_note {
        kit::note(ui, note);
    }

    // 3D Viewport Controls section (Explode 0-100%, Mechanical X-Ray, Collision AABBs, Gizmo)
    kit::section(
        ui,
        "asm-3d-controls",
        "3D Assembly View",
        true,
        None,
        |ui| {
            let mut explode_pct = state.explode_fraction * 100.0;
            if kit::slider_row(ui, "Explode", &mut explode_pct, 0.0..=100.0, |v| {
                format!("{:.0}%", v)
            }) {
                state.explode_fraction = (explode_pct / 100.0).clamp(0.0, 1.0);
            }
            let enc_choices = [
                (MechanicalDisplayMode::Solid, "Solid".to_owned()),
                (MechanicalDisplayMode::XRay, "X-Ray".to_owned()),
                (MechanicalDisplayMode::Hidden, "Off".to_owned()),
            ];
            kit::choice_row(
                ui,
                "Enclosure / Mechanical",
                &mut state.mechanical_mode,
                &enc_choices,
            );
            state.visibility.port_gizmos = state.show_ports;
            let _ = scene_visibility_rows(ui, &mut state.visibility, true);
            state.show_ports = state.visibility.port_gizmos;
            if kit::check_row(
                ui,
                "Check Mating Plugs vs. Enclosure",
                &mut state.check_mating_plugs,
            ) {
                state.recheck_current();
            }
            kit::check_row(ui, "Follow-the-Net X-Ray", &mut state.follow_net_xray);
            follow_glow_row(ui, &mut state.follow_net_glow);
            kit::check_row(ui, "Collision AABBs", &mut state.show_collision_aabbs);
            if kit::check_row(ui, "Measure / Dimension (D)", &mut state.measure_mode)
                && !state.measure_mode
            {
                state.measure_pick_a = None;
                state.measure_result = None;
                state.measure_mate_draft.open = false;
            }
            if state.measure_mode || state.measure_result.is_some() {
                render_measure_panel(ui, state);
            }
            if kit::check_row(ui, "Mate / Connect Port", &mut state.mate_connect_mode) {
                if state.mate_connect_mode {
                    state.show_ports = true;
                } else {
                    state.selected_port_a = None;
                }
            }
            kit::check_row(ui, "3D Hub Notes", &mut state.show_3d_notes);

            if state.mate_connect_mode {
                render_port_mate_connect_panel(ui, state);
            }

            let gizmo_choices = [
                (GizmoMode::None, "Off".to_owned()),
                (GizmoMode::Translate, "Translate (XYZ)".to_owned()),
                (GizmoMode::Rotate, "Rotate (XYZ)".to_owned()),
            ];
            kit::choice_row(ui, "Gizmo", &mut state.gizmo_mode, &gizmo_choices);

            if let Some(AssemblyMemberRef::Board(occ_id)) = state.selected_member.clone() {
                let is_mated = state
                    .loaded
                    .as_ref()
                    .is_some_and(|l| board_is_mated(&l.spec, &occ_id));
                let resolved_board = state
                    .loaded
                    .as_ref()
                    .and_then(|l| l.resolve_occurrence_board_id(&occ_id).ok());
                if is_mated && state.gizmo_mode != GizmoMode::None {
                    kit::warning_row(
                        ui,
                        "Selected board is parametrically mated. Click Detach mate before dragging with the gizmo.",
                    );
                }
                kit::actions(ui, |ui| {
                    let iso_label = if state.isolated_board.as_deref() == Some(occ_id.as_str()) {
                        "Show all"
                    } else {
                        "Isolate"
                    };
                    if ui_kit::button(ui, iso_label, Button::Small).clicked() {
                        if state.isolated_board.as_deref() == Some(occ_id.as_str()) {
                            state.isolated_board = None;
                        } else {
                            state.isolated_board = Some(occ_id.clone());
                        }
                    }
                    if is_mated
                        && ui_kit::button(ui, "Detach mate", Button::Small).clicked()
                        && let Err(e) = state.detach_board_mate(&occ_id)
                    {
                        state.error = Some(e);
                    }
                    if ui_kit::button(ui, "Snap Connectors", Button::Small).clicked()
                        && let Err(e) = state.snap_selected_board_connectors()
                    {
                        state.error = Some(e);
                    }
                    let return_label = match &resolved_board {
                        Some(bid) if bid != &occ_id => format!("Return to {bid}"),
                        _ => format!("Return to {occ_id}"),
                    };
                    if ui_kit::button(ui, return_label, Button::Small).clicked() {
                        match state
                            .loaded
                            .as_ref()
                            .ok_or_else(|| "No active assembly".to_owned())
                            .and_then(|l| l.resolve_occurrence_board_id(&occ_id))
                        {
                            Ok(board_id) => {
                                state
                                    .pending_actions
                                    .push(AssemblyUiAction::ReturnToBoard(board_id));
                            }
                            Err(err) => {
                                state.error = Some(err);
                            }
                        }
                    }
                });
            }
        },
    );

    // 1-Click Holistic Hub Sync & 3D Note Pin Composer
    kit::section(ui, "asm-hub-sync", "Holistic Hub Sync", false, None, |ui| {
        kit::text_row(ui, "Hub project", &mut state.hub_project_input);
        let stale = state.missing_or_stale_boards();
        if !stale.is_empty() {
            kit::refusal_wrapped(
                ui,
                "Sync blocked: resolve missing or stale pinned board references first.",
            );
        }
        if let Some(rev) = state.last_hub_assembly_rev {
            kit::value_row(ui, "Last synced", &format!("Assembly rev #{rev}"));
        }
        if let Some(bom) = &state.rolled_up_bom {
            kit::value_row(
                ui,
                "Rolled-up BOM",
                &format!(
                    "{} boards · {} unique lines · {} fitted parts",
                    bom.boards_included, bom.unique_lines, bom.total_fitted_parts
                ),
            );
        }
        kit::actions(ui, |ui| {
            let can_sync = !state.hub_sync_busy && state.loaded.is_some() && stale.is_empty();
            ui.add_enabled_ui(can_sync, |ui| {
                if ui_kit::button(ui, "1-Click Sync to Hub", Button::Primary).clicked() {
                    state
                        .pending_actions
                        .push(AssemblyUiAction::TriggerHolisticHubSync);
                }
            });
        });

        if let Some(member) = state.selected_member.clone() {
            kit::rule(ui);
            kit::text_row(ui, "3D Note", &mut state.draft_note_body);
            let can_pin = !state.draft_note_body.trim().is_empty();
            kit::actions(ui, |ui| {
                ui.add_enabled_ui(can_pin, |ui| {
                    if ui_kit::button(
                        ui,
                        format!("Pin note on {}", member.node_key()),
                        Button::Small,
                    )
                    .clicked()
                    {
                        let body = state.draft_note_body.trim().to_owned();
                        state.draft_note_body.clear();
                        state.pending_actions.push(AssemblyUiAction::CreateNotePin {
                            node_key: member.node_key(),
                            local_pos_mm: [0.0, 0.0, 2.0],
                            normal_dir: [0.0, 0.0, 1.0],
                            body,
                        });
                    }
                });
            });
        }
    });

    kit::rule(ui);

    // Tabbed Assembly Details (reusing the exact same tab renderers!)
    ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
    egui::ScrollArea::vertical()
        .id_salt("asm-dock-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            match state.tab {
                AssemblyTab::BoardsMates => render_boards_tab(ctx, ui, state),
                AssemblyTab::Interconnects => render_interconnects_tab(ui, state),
                AssemblyTab::Erc3d => render_erc_tab(ui, state),
                AssemblyTab::BomPanel => render_bom_panel_tab(ctx, ui, state),
            }
            ui.add_space(12.0);
        });
}

/// Parsed fields of an `assembly.net_name_mismatch` ERC finding for one-click
/// Net Bridge approval (Decision D2).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedNetMismatch {
    connection_id: Option<String>,
    board_a: String,
    net_a: String,
    board_b: String,
    net_b: String,
}

fn parse_net_name_mismatch_finding(finding: &AssemblyFinding) -> Option<ParsedNetMismatch> {
    if finding.code != "assembly.net_name_mismatch" {
        return None;
    }
    let marker = "joins differing net names '";
    let start = finding.message.find(marker)? + marker.len();
    let rest = finding.message.get(start..)?;
    let (lhs, after_lhs) = rest.split_once("' ↔ '")?;
    let (rhs, _) = after_lhs.split_once('\'')?;
    let (board_a, net_a) = lhs.split_once(':')?;
    let (board_b, net_b) = rhs.split_once(':')?;
    if board_a.is_empty() || net_a.is_empty() || board_b.is_empty() || net_b.is_empty() {
        return None;
    }
    Some(ParsedNetMismatch {
        connection_id: finding.interconnect.clone(),
        board_a: board_a.to_owned(),
        net_a: net_a.to_owned(),
        board_b: board_b.to_owned(),
        net_b: net_b.to_owned(),
    })
}

fn next_unique_bridge_id(spec: &AssemblySpec, net_a: &str, net_b: &str) -> String {
    let sanitize = |s: &str| -> String {
        let out: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(16)
            .collect();
        if out.is_empty() {
            "net".to_owned()
        } else {
            out.to_ascii_lowercase()
        }
    };
    let base = format!("bridge_{}_{}", sanitize(net_a), sanitize(net_b));
    if spec.net_bridge(&base).is_none() {
        return base;
    }
    spec.next_bridge_id(&format!("{base}_"))
}

/// Evaluate whether two placed ports are compatible under their natural mating or
/// connection mode (FFC -> FlexInterconnect, Header/Mezzanine -> DirectMate,
/// Standoff/Hole/Alignment -> MechanicalMate, WireToBoard -> CableHarness).
fn best_port_compatibility(
    a: &sparksmith_core::interface::package::PlacedPort,
    b: &sparksmith_core::interface::package::PlacedPort,
) -> (bool, Vec<sparksmith_assembly::CompatibilityIssue>) {
    use sparksmith_core::library::port::PortInterface as PI;
    let primary_mode = match (&a.interface, &b.interface) {
        (PI::FfcFpc { .. }, PI::FfcFpc { .. }) => CompatibilityMode::FlexInterconnect {
            cable_thickness_nm: None,
        },
        (PI::PinHeader { .. }, PI::PinHeader { .. })
        | (PI::Mezzanine { .. }, PI::Mezzanine { .. }) => CompatibilityMode::DirectMate {
            clocking_mdeg: Angle::ZERO,
        },
        (PI::WireToBoard { .. }, PI::WireToBoard { .. }) => CompatibilityMode::CableHarness,
        _ => CompatibilityMode::MechanicalMate {
            clocking_mdeg: Angle::ZERO,
        },
    };
    let report: CompatibilityReport = check_placed_port_compatibility(a, b, primary_mode);
    (report.compatible, report.issues)
}

fn handle_port_gizmo_interaction(
    ui: &egui::Ui,
    state: &mut AssemblyInspectorState,
    scene: &SceneController,
) -> bool {
    let Some(loaded) = state.loaded.as_ref() else {
        return false;
    };
    let (pointer_pos, primary_clicked) =
        ui.input(|i| (i.pointer.hover_pos(), i.pointer.primary_clicked()));
    let Some(pointer) = pointer_pos else {
        state.hovered_port = None;
        return false;
    };
    let explode = f64::from(state.explode_fraction.clamp(0.0, 1.0));
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let all_ports = loaded.resolved.all_resolved_ports(&loaded.spec, &refs);

    let mut nearest: Option<(f32, ResolvedPort)> = None;
    for rp in all_ports {
        let mut origin = rp.origin_mm;
        if let Some(bid) = rp.port_ref.board_id()
            && let Some(idx) = loaded.spec.boards.iter().position(|b| b.id == bid)
        {
            origin[2] += (idx as f64) * 24.0 * explode;
        }
        let Some(screen) = scene.viewport.project_world_to_screen(origin) else {
            continue;
        };
        let dist = pointer.distance(screen);
        if dist <= 16.0 && nearest.as_ref().is_none_or(|(best, _)| dist < *best) {
            nearest = Some((dist, rp));
        }
    }

    let Some((_, hit_port)) = nearest else {
        state.hovered_port = None;
        return false;
    };
    state.hovered_port = Some(hit_port.port_ref.clone());

    if !primary_clicked || !state.mate_connect_mode {
        return false;
    }

    match state.selected_port_a.clone() {
        None => {
            state.selected_port_a = Some(hit_port.port_ref.clone());
            state.status_note = Some(format!(
                "Port A selected: {}. Click a compatible green port on another board.",
                hit_port.port_ref.display_label()
            ));
        }
        Some(port_a) if port_a == hit_port.port_ref => {
            state.selected_port_a = None;
        }
        Some(port_a) => {
            if port_a.body_key() == hit_port.port_ref.body_key() {
                state.error = Some("Cannot mate or connect a board to itself.".into());
            } else if let Ok(ra) = loaded.resolved.resolve_port(&port_a, &refs) {
                let (ok, issues) = best_port_compatibility(&ra.local, &hit_port.local);
                if ok {
                    let is_mech_only = matches!(
                        ra.local.interface,
                        sparksmith_core::library::port::PortInterface::ThreadedFastener { .. }
                            | sparksmith_core::library::port::PortInterface::ClearanceHole { .. }
                            | sparksmith_core::library::port::PortInterface::AlignmentFeature { .. }
                    );
                    let res = if is_mech_only {
                        state.add_port_mate(port_a, hit_port.port_ref, MateKind::Coaxial)
                    } else {
                        state.add_port_connection(port_a, hit_port.port_ref)
                    };
                    match res {
                        Ok(_) => state.selected_port_a = None,
                        Err(e) => state.error = Some(e),
                    }
                } else {
                    let msg = issues
                        .into_iter()
                        .map(|i| i.message)
                        .collect::<Vec<_>>()
                        .join("; ");
                    state.error = Some(format!("Incompatible ports: {msg}"));
                }
            }
        }
    }
    true
}

fn render_port_mate_connect_panel(ui: &mut egui::Ui, state: &mut AssemblyInspectorState) {
    let Some(loaded) = state.loaded.as_ref() else {
        return;
    };
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let all_ports = loaded.resolved.all_resolved_ports(&loaded.spec, &refs);
    if all_ports.is_empty() {
        kit::note(ui, "No MatingPorts found on the boards in this assembly.");
        return;
    }

    let mut select_a: Option<Option<PortRef>> = None;
    let mut create_mate: Option<(PortRef, PortRef, MateKind)> = None;
    let mut create_conn: Option<(PortRef, PortRef)> = None;

    if let Some(port_a_ref) = state.selected_port_a.clone() {
        kit::value_row(ui, "Port A", &port_a_ref.display_label());
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Clear Port A", Button::Small).clicked() {
                select_a = Some(None);
            }
        });
        if let Ok(port_a) = loaded.resolved.resolve_port(&port_a_ref, &refs) {
            let mut compat_found = 0usize;
            for rp in &all_ports {
                if rp.port_ref.body_key() == port_a_ref.body_key() {
                    continue;
                }
                let (ok, issues) = best_port_compatibility(&port_a.local, &rp.local);
                if ok {
                    compat_found += 1;
                    kit::value_row(ui, &rp.port_ref.display_label(), "Compatible");
                    kit::actions(ui, |ui| {
                        let is_ffc = matches!(
                            port_a.local.interface,
                            sparksmith_core::library::port::PortInterface::FfcFpc { .. }
                        );
                        if !is_ffc && ui_kit::button(ui, "Mate", Button::Small).clicked() {
                            let kind = match port_a.local.interface {
                                sparksmith_core::library::port::PortInterface::ThreadedFastener { .. }
                                | sparksmith_core::library::port::PortInterface::ClearanceHole { .. } => {
                                    MateKind::Coaxial
                                }
                                _ => MateKind::Rigid,
                            };
                            create_mate = Some((port_a_ref.clone(), rp.port_ref.clone(), kind));
                        }
                        let is_electrical = !matches!(
                            port_a.local.interface,
                            sparksmith_core::library::port::PortInterface::ThreadedFastener { .. }
                                | sparksmith_core::library::port::PortInterface::ClearanceHole { .. }
                                | sparksmith_core::library::port::PortInterface::AlignmentFeature { .. }
                        );
                        if is_electrical && ui_kit::button(ui, "Connect", Button::Primary).clicked()
                        {
                            create_conn = Some((port_a_ref.clone(), rp.port_ref.clone()));
                        }
                    });
                } else if state.hovered_port.as_ref() == Some(&rp.port_ref)
                    && let Some(first) = issues.first()
                {
                    kit::warning_row(
                        ui,
                        &format!("{}: {}", rp.port_ref.display_label(), first.message),
                    );
                }
            }
            if compat_found == 0 {
                kit::note(ui, "No compatible ports found on other boards.");
            }
        }
    } else {
        kit::note(ui, "Click a port gizmo in 3D or pick Port A below:");
        for rp in all_ports.iter().take(8) {
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, rp.port_ref.display_label(), Button::Small).clicked() {
                    select_a = Some(Some(rp.port_ref.clone()));
                }
            });
        }
    }

    if let Some(next_a) = select_a {
        state.selected_port_a = next_a;
    }
    if let Some((a, b, kind)) = create_mate {
        match state.add_port_mate(a, b, kind) {
            Ok(_) => state.selected_port_a = None,
            Err(e) => state.error = Some(e),
        }
    }
    if let Some((a, b)) = create_conn {
        match state.add_port_connection(a, b) {
            Ok(_) => state.selected_port_a = None,
            Err(e) => state.error = Some(e),
        }
    }
}

/// Resolve a `LinkedMechanicalRef::design_path` relative to `base_dir` (when relative).
fn resolve_mechanical_design_path(
    design_path: Option<&str>,
    base_dir: Option<&Path>,
) -> Option<PathBuf> {
    let raw = design_path?.trim();
    if raw.is_empty() {
        return None;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else if let Some(dir) = base_dir {
        Some(dir.join(p))
    } else {
        Some(p.to_path_buf())
    }
}

fn is_solidcraft_mechanical_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sc") || ext.eq_ignore_ascii_case("solidcraft"))
}

/// Load all resolvable SolidCraft `.sc` / `.solidcraft` designs for
/// `spec.linked_mechanicals` (from external paths or in-container `mechanical/`
/// payloads), reusing `cache` so unchanged designs are never re-opened.
///
/// Also returns exact load failure messages keyed by `LinkedMechanicalRef::id`
/// for any entry whose geometry could not be loaded so ERC surfaces
/// `assembly.geometry_unavailable`.
fn load_cached_mechanical_designs(
    spec: &AssemblySpec,
    base_dir: Option<&Path>,
    container_entries: &BTreeMap<String, sparksmith_core::model::PreservedEntry>,
    mechanical_manifest: &[(String, String)],
    cache: &mut MechanicalDesignCache,
) -> (
    BTreeMap<String, Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>>,
    BTreeMap<String, String>,
) {
    let container_bytes: BTreeMap<String, &[u8]> = container_entries
        .iter()
        .map(|(k, v)| (k.clone(), v.as_slice()))
        .collect();
    let mut out = BTreeMap::new();
    let mut load_failures = BTreeMap::new();
    for lm in &spec.linked_mechanicals {
        let mut errors: Vec<String> = Vec::new();
        if let Some(sc_path) = resolve_mechanical_design_path(lm.design_path.as_deref(), base_dir) {
            if !is_solidcraft_mechanical_path(&sc_path) {
                errors.push(format!(
                    "unsupported mechanical format for '{}' (expected .sc or .solidcraft)",
                    sc_path.display()
                ));
            } else {
                match cache.load(&sc_path, None) {
                    Ok(loaded) => {
                        out.insert(lm.id.clone(), loaded);
                        continue;
                    }
                    Err(err) => {
                        errors.push(err);
                    }
                }
            }
        }
        if let Some(bytes) = sparksmith_solidcraft::mechanical_mesh::find_container_mechanical_bytes(
            lm,
            &container_bytes,
            mechanical_manifest,
        ) {
            match cache.load_bytes(bytes) {
                Ok(loaded) => {
                    out.insert(lm.id.clone(), loaded);
                    continue;
                }
                Err(err) => {
                    errors.push(err);
                }
            }
        } else if let Some(mid) = lm.mechanical_id.as_deref() {
            if let Some((_, archive_path)) = mechanical_manifest.iter().find(|(id, _)| id == mid) {
                if !is_solidcraft_mechanical_path(Path::new(archive_path)) {
                    errors.push(format!(
                        "embedded mechanical '{mid}' ('{archive_path}') has unsupported format (expected .sc or .solidcraft)"
                    ));
                } else {
                    errors.push(format!(
                        "embedded mechanical '{mid}' ('{archive_path}') is missing from the project container"
                    ));
                }
            } else {
                errors.push(format!(
                    "embedded mechanical '{mid}' (mechanical/{mid}.sc) is missing from the project container"
                ));
            }
        }
        let reason = if errors.is_empty() {
            "linked mechanical has neither a design_path nor an embedded mechanical_id".to_owned()
        } else {
            errors.join("; ")
        };
        load_failures.insert(lm.id.clone(), reason);
    }
    (out, load_failures)
}

/// Solve an assembly with real SolidCraft `NamedOrigin` mechanical ports wired
/// into [`ResolvedAssembly::solve_with`], then run full solid-mesh enclosure
/// interference & opening-clearance ERC and unified BOM rollup against the
/// exact solved poses.
fn solve_assembly_with_options(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    base_dir: Option<&Path>,
    container_entries: &BTreeMap<String, sparksmith_core::model::PreservedEntry>,
    mechanical_manifest: &[(String, String)],
    cache: &mut MechanicalDesignCache,
    options: AssemblyCheckOptions,
) -> Result<(ResolvedAssembly, AssemblyCheckReport, UnifiedAssemblyBom), String> {
    let (loaded_mechs, load_failures) = load_cached_mechanical_designs(
        spec,
        base_dir,
        container_entries,
        mechanical_manifest,
        cache,
    );
    let mech_ports: BTreeMap<String, Vec<sparksmith_core::interface::package::PlacedPort>> =
        loaded_mechs
            .iter()
            .filter(|(_, d)| !d.named_origins.is_empty())
            .map(|(id, d)| (id.clone(), d.named_origins.clone()))
            .collect();
    let resolved =
        ResolvedAssembly::solve_with(spec, projects, &mech_ports, &SolidCraftAssemblySolver)?;
    let mut mech_meshes = Vec::new();
    for (id, design) in &loaded_mechs {
        let to_assembly = resolved
            .mechanicals
            .get(id)
            .map_or(Transform3::IDENTITY, |rm| rm.transform);
        mech_meshes.extend(design.to_assembly_solid_meshes(id, &to_assembly));
    }
    let report = sparksmith_assembly::erc::check_resolved_assembly_with_mechanical_state(
        spec,
        &resolved,
        projects,
        &mech_meshes,
        &load_failures,
        options,
    )?;
    let bom = build_unified_bom_with_resolved(spec, &resolved, projects)?;
    Ok((resolved, report, bom))
}

fn body_explode_z(
    loaded: &LoadedAssembly,
    body_id: &str,
    is_mechanical: bool,
    explode: f64,
) -> f64 {
    if is_mechanical {
        loaded
            .resolved
            .mechanicals
            .keys()
            .position(|k| k == body_id)
            .map_or(0.0, |idx| {
                ((loaded.spec.boards.len() + idx) as f64 * 24.0 + 18.0) * explode
            })
    } else {
        loaded
            .spec
            .boards
            .iter()
            .position(|b| b.id == body_id)
            .map_or(0.0, |idx| (idx as f64) * 24.0 * explode)
    }
}

impl AssemblyInspectorState {
    /// Canonical assembly solver for all workspace sync, edit, undo, redo, and
    /// recheck paths: always includes embedded container mechanical enclosures,
    /// reuses `self.mechanical_cache`, and applies `self.check_mating_plugs`.
    fn solve_spec_with_state(
        &mut self,
        spec: &AssemblySpec,
        projects: &BTreeMap<String, Project>,
        base_dir: Option<&Path>,
    ) -> Result<(ResolvedAssembly, AssemblyCheckReport, UnifiedAssemblyBom), String> {
        if spec.boards.is_empty() {
            return Ok((
                empty_resolved_assembly(),
                empty_check_report(),
                empty_unified_bom(),
            ));
        }
        spec.validate()?;
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        solve_assembly_with_options(
            spec,
            &refs,
            base_dir,
            &self.container_mechanical_entries,
            &self.container_mechanical_manifest,
            &mut self.mechanical_cache,
            AssemblyCheckOptions {
                check_mating_plugs: self.check_mating_plugs,
            },
        )
    }

    /// Solve a candidate [`AssemblySpec`] against explicit `projects` and embedded
    /// container mechanicals without mutating `self.loaded`.
    fn solve_spec_with_projects(
        &mut self,
        candidate: &AssemblySpec,
        projects: &BTreeMap<String, Project>,
        base_dir: Option<&Path>,
    ) -> Result<(ResolvedAssembly, AssemblyCheckReport, UnifiedAssemblyBom), String> {
        if candidate.boards.is_empty() {
            return Ok((
                empty_resolved_assembly(),
                empty_check_report(),
                empty_unified_bom(),
            ));
        }
        candidate.validate()?;
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        solve_assembly_with_options(
            candidate,
            &refs,
            base_dir,
            &self.container_mechanical_entries,
            &self.container_mechanical_manifest,
            &mut self.mechanical_cache,
            AssemblyCheckOptions {
                check_mating_plugs: self.check_mating_plugs,
            },
        )
    }

    /// Solve a candidate [`AssemblySpec`] against the currently loaded projects
    /// and embedded container mechanicals without mutating `self.loaded`.
    fn solve_candidate_on_loaded(
        &mut self,
        candidate: &AssemblySpec,
    ) -> Result<(ResolvedAssembly, AssemblyCheckReport, UnifiedAssemblyBom), String> {
        let Some(loaded) = self.loaded.as_ref() else {
            return Err("No active assembly".into());
        };
        if candidate.boards.is_empty() {
            return Ok((
                empty_resolved_assembly(),
                empty_check_report(),
                empty_unified_bom(),
            ));
        }
        candidate.validate()?;
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let base_dir = loaded.path.as_deref().and_then(Path::parent);
        solve_assembly_with_options(
            candidate,
            &refs,
            base_dir,
            &self.container_mechanical_entries,
            &self.container_mechanical_manifest,
            &mut self.mechanical_cache,
            AssemblyCheckOptions {
                check_mating_plugs: self.check_mating_plugs,
            },
        )
    }

    /// Re-solve `self.loaded` in place through the canonical path that always
    /// includes embedded container enclosures and active check options.
    fn recompute_current(&mut self) -> Result<(), String> {
        let solved = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            if loaded.spec.boards.is_empty() {
                Ok((
                    empty_resolved_assembly(),
                    empty_check_report(),
                    empty_unified_bom(),
                ))
            } else {
                loaded.spec.validate().and_then(|()| {
                    let refs: BTreeMap<String, &Project> = loaded
                        .projects
                        .iter()
                        .map(|(k, v)| (k.clone(), v))
                        .collect();
                    let base_dir = loaded.path.as_deref().and_then(Path::parent);
                    solve_assembly_with_options(
                        &loaded.spec,
                        &refs,
                        base_dir,
                        &self.container_mechanical_entries,
                        &self.container_mechanical_manifest,
                        &mut self.mechanical_cache,
                        AssemblyCheckOptions {
                            check_mating_plugs: self.check_mating_plugs,
                        },
                    )
                })
            }
        };
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        match solved {
            Ok((resolved, report, unified_bom)) => {
                loaded.resolved = resolved;
                loaded.report = report;
                loaded.unified_bom = unified_bom;
                loaded.solve_error = None;
                Ok(())
            }
            Err(err) => {
                loaded.solve_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Re-run ERC & mechanical interference checks on the currently loaded
    /// assembly with the active `check_mating_plugs` setting.
    pub fn recheck_current(&mut self) {
        if self.loaded.is_none() {
            return;
        }
        match self.recompute_current() {
            Ok(()) => self.error = None,
            Err(err) => self.error = Some(err),
        }
    }

    /// Toggle interactive 3D Measure / Dimension mode (`D` / `Shift+D`).
    pub fn toggle_measure_mode(&mut self) {
        self.measure_mode = !self.measure_mode;
        if self.measure_mode {
            self.gizmo_mode = GizmoMode::None;
            self.mate_connect_mode = false;
            self.status_note = Some(
                "Measure mode: click two ports, board faces, or enclosure walls (Esc cancels)."
                    .into(),
            );
        } else {
            self.measure_pick_a = None;
            self.measure_mate_draft.open = false;
        }
    }

    /// Cancel active measurement picks first, or exit Measure mode if empty (`Escape`).
    pub fn cancel_measure(&mut self) {
        if self.measure_pick_a.is_some()
            || self.measure_result.is_some()
            || self.measure_mate_draft.open
        {
            self.measure_pick_a = None;
            self.measure_result = None;
            self.measure_mate_draft.open = false;
        } else {
            self.measure_mode = false;
        }
    }

    /// Cycle linked `.sc` enclosure display mode (`Hidden → X-Ray → Solid → Hidden`).
    pub fn cycle_mechanical_mode(&mut self) -> MechanicalDisplayMode {
        self.mechanical_mode = self.mechanical_mode.next();
        self.mechanical_mode
    }

    /// Record one picked entity in Measure mode; the second pick computes the
    /// exact Euclidean minimum distance + `ΔX/ΔY/ΔZ` in unexploded coordinates.
    pub fn record_measure_pick(&mut self, pick: MeasurePick) {
        match self.measure_pick_a.take() {
            None => {
                self.measure_result = None;
                self.measure_mate_draft.open = false;
                self.status_note = Some(format!(
                    "Measure from {}: click second face, port, or enclosure wall.",
                    pick.label
                ));
                self.measure_pick_a = Some(pick);
            }
            Some(pick_a) => {
                let result = compute_measure_result(pick_a, pick);
                self.measure_mate_draft.offset_mm_input = format!("{:.3}", result.distance_mm);
                self.measure_mate_draft.kind = if result.parallel_planes {
                    MateKind::PlanarFlush
                } else {
                    MateKind::Rigid
                };
                self.measure_mate_draft.open = false;
                self.status_note = Some(result.pill_label());
                self.measure_result = Some(result);
            }
        }
    }

    /// Convert the active 3D measurement into a parametric driving [`AssemblyMate`]
    /// (`PlanarFlush` or `Rigid` with `offset_mm`) solved live via
    /// [`SolidCraftAssemblySolver`]. When both bodies are grounded, ungrounds
    /// body A (`move_body_a == true`) or body B (`move_body_a == false`).
    pub fn convert_measurement_to_driving_mate(
        &mut self,
        kind: MateKind,
        offset_mm: f64,
        move_body_a: bool,
    ) -> Result<String, String> {
        let Some(result) = self.measure_result.clone() else {
            return Err("No active measurement to convert into a driving mate".into());
        };
        if !offset_mm.is_finite() {
            return Err("Offset must be a finite number in millimetres".into());
        }
        let key_a = (result.pick_a.body_id.clone(), result.pick_a.is_mechanical);
        let key_b = (result.pick_b.body_id.clone(), result.pick_b.is_mechanical);
        if key_a == key_b {
            return Err("Pick faces on two different bodies to create a driving mate".into());
        }
        let offset_nm = Nm::from_mm_f64_rounded(offset_mm).map_err(|e| e.to_string())?;

        let (unground_bodies, mate_id) = {
            let Some(loaded) = self.loaded.as_ref() else {
                return Err("No active assembly".into());
            };
            let is_grounded = |spec: &AssemblySpec, id: &str, is_mech: bool| -> bool {
                if is_mech {
                    spec.linked_mechanicals
                        .iter()
                        .find(|m| m.id == id)
                        .is_some_and(|m| m.grounded)
                } else {
                    spec.boards
                        .iter()
                        .find(|b| b.id == id)
                        .is_some_and(|b| b.grounded)
                }
            };
            let a_grounded = is_grounded(&loaded.spec, &key_a.0, key_a.1);
            let b_grounded = is_grounded(&loaded.spec, &key_b.0, key_b.1);
            let mut unground = Vec::new();
            if a_grounded && b_grounded {
                if move_body_a {
                    unground.push(key_a);
                } else {
                    unground.push(key_b);
                }
            }
            (unground, loaded.spec.next_mate_id("mate_dim_"))
        };

        // Ensure face normals oppose each other for PlanarFlush / Rigid face-to-face
        // mating (`z_a · z_b = -1` in SolidCraft `Snap::Frame` with `flip = false`).
        let dot_n = dot3_f64(result.pick_a.normal, result.pick_b.normal);
        let port_b = if dot_n > 0.0
            && let PortRef::FaceFrame {
                body,
                mechanical,
                frame,
                body_name,
                face_name,
            } = result.pick_b.port_ref.clone()
        {
            let tf = frame.to_transform3();
            let neg_z = [-tf.rotation[0][2], -tf.rotation[1][2], -tf.rotation[2][2]];
            let x = [tf.rotation[0][0], tf.rotation[1][0], tf.rotation[2][0]];
            PortRef::FaceFrame {
                body,
                mechanical,
                frame: TransformSpec::from_frame(tf.translation, neg_z, Some(x)),
                body_name,
                face_name,
            }
        } else {
            result.pick_b.port_ref.clone()
        };

        // SolidCraft `Joint.offset` shifts B along A's `+Z` (`mating_axis`).
        // Sign the offset so positive user clearance preserves the measured side of A.
        let sign = {
            let d = [
                result.witness_b_mm[0] - result.witness_a_mm[0],
                result.witness_b_mm[1] - result.witness_a_mm[1],
                result.witness_b_mm[2] - result.witness_a_mm[2],
            ];
            let proj = dot3_f64(d, result.pick_a.normal);
            if proj < -1e-6 { -1.0 } else { 1.0 }
        };
        let signed_offset_nm =
            Nm::from_mm_f64_rounded(offset_nm.to_mm_f64() * sign).map_err(|e| e.to_string())?;

        self.apply_assembly_command(
            AssemblyCommand::AddOrUpdateMate {
                id: Some(mate_id.clone()),
                replace_existing: false,
                port_a: result.pick_a.port_ref.clone(),
                port_b,
                kind,
                clocking_mdeg: Angle::ZERO,
                offset_nm: signed_offset_nm,
                suppressed: false,
                unground_bodies,
                check_compatibility: false,
            },
            Some(format!("driving mate '{mate_id}'")),
            true,
        )?;
        self.measure_mate_draft.open = false;
        self.status_note = Some(format!(
            "Created driving mate '{mate_id}' ({:.2} mm) solved live.",
            offset_mm
        ));
        Ok(mate_id)
    }
}

fn dot3_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale3_f64(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn cross3_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dist2_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    let d = sub3_f64(a, b);
    dot3_f64(d, d)
}

fn norm_f64(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let l = dot3_f64(v, v).sqrt();
    if l.is_finite() && l > 1e-12 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        fallback
    }
}

fn tangent_for_normal(n: [f64; 3]) -> [f64; 3] {
    if n[2].abs() < 0.9 {
        norm_f64(cross3_f64([0.0, 0.0, 1.0], n), [1.0, 0.0, 0.0])
    } else {
        [1.0, 0.0, 0.0]
    }
}

/// Closest point on triangle `(a, b, c)` to query point `p` (Ericson, Real-Time Collision Detection).
fn closest_point_on_triangle(p: [f64; 3], tri: [[f64; 3]; 3]) -> [f64; 3] {
    let [a, b, c] = tri;
    let ab = sub3_f64(b, a);
    let ac = sub3_f64(c, a);
    let ap = sub3_f64(p, a);
    let d1 = dot3_f64(ab, ap);
    let d2 = dot3_f64(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }

    let bp = sub3_f64(p, b);
    let d3 = dot3_f64(ab, bp);
    let d4 = dot3_f64(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return add3_f64(a, scale3_f64(ab, v));
    }

    let cp = sub3_f64(p, c);
    let d5 = dot3_f64(ab, cp);
    let d6 = dot3_f64(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return add3_f64(a, scale3_f64(ac, w));
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return add3_f64(b, scale3_f64(sub3_f64(c, b), w));
    }

    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    add3_f64(a, add3_f64(scale3_f64(ab, v), scale3_f64(ac, w)))
}

/// Closest point pair between two 3D line segments `p0..p1` and `q0..q1`.
fn closest_points_segments(
    p0: [f64; 3],
    p1: [f64; 3],
    q0: [f64; 3],
    q1: [f64; 3],
) -> ([f64; 3], [f64; 3]) {
    let d1 = sub3_f64(p1, p0);
    let d2 = sub3_f64(q1, q0);
    let r = sub3_f64(p0, q0);
    let a = dot3_f64(d1, d1);
    let e = dot3_f64(d2, d2);
    let f = dot3_f64(d2, r);
    let (s, t) = if a <= 1e-18 && e <= 1e-18 {
        (0.0, 0.0)
    } else if a <= 1e-18 {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = dot3_f64(d1, r);
        if e <= 1e-18 {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = dot3_f64(d1, d2);
            let denom = a * e - b * b;
            let mut s = if denom.abs() > 1e-18 {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    (
        add3_f64(p0, scale3_f64(d1, s)),
        add3_f64(q0, scale3_f64(d2, t)),
    )
}

/// Exact closest witness point pair between two 3D triangles.
fn closest_points_triangles(ta: [[f64; 3]; 3], tb: [[f64; 3]; 3]) -> ([f64; 3], [f64; 3], f64) {
    let mut best_a = ta[0];
    let mut best_b = tb[0];
    let mut best_d2 = dist2_f64(best_a, best_b);

    let mut consider = |pa: [f64; 3], pb: [f64; 3]| {
        let d2 = dist2_f64(pa, pb);
        if d2 < best_d2 {
            best_d2 = d2;
            best_a = pa;
            best_b = pb;
        }
    };

    // 1. Vertices of A to triangle B, and vertices of B to triangle A.
    for v in ta {
        consider(v, closest_point_on_triangle(v, tb));
    }
    for v in tb {
        consider(closest_point_on_triangle(v, ta), v);
    }
    // 2. All 9 edge-edge pairs.
    let edges_a = [(ta[0], ta[1]), (ta[1], ta[2]), (ta[2], ta[0])];
    let edges_b = [(tb[0], tb[1]), (tb[1], tb[2]), (tb[2], tb[0])];
    for (a0, a1) in edges_a {
        for (b0, b1) in edges_b {
            let (pa, pb) = closest_points_segments(a0, a1, b0, b1);
            consider(pa, pb);
        }
    }
    (best_a, best_b, best_d2)
}

/// Compute exact Euclidean minimum distance + orthogonal `ΔX/ΔY/ΔZ` between
/// two picked entities in unexploded assembly coordinates.
pub fn compute_measure_result(pick_a: MeasurePick, pick_b: MeasurePick) -> MeasureResult {
    let parallel_planes = pick_a.is_planar
        && pick_b.is_planar
        && dot3_f64(pick_a.normal, pick_b.normal).abs() >= 1.0 - 1e-4;

    let (witness_a_mm, witness_b_mm) = if parallel_planes {
        // Exact perpendicular plane-to-plane clearance anchored at pick A's witness point.
        let n = norm_f64(pick_a.normal, [0.0, 0.0, 1.0]);
        let signed = dot3_f64(sub3_f64(pick_b.point_mm, pick_a.point_mm), n);
        let b_proj = add3_f64(pick_a.point_mm, scale3_f64(n, signed));
        (pick_a.point_mm, b_proj)
    } else if !pick_a.face_triangles.is_empty() && !pick_b.face_triangles.is_empty() {
        let mut best = (pick_a.point_mm, pick_b.point_mm, f64::INFINITY);
        for &ta in pick_a.face_triangles.iter().take(128) {
            for &tb in pick_b.face_triangles.iter().take(128) {
                let (pa, pb, d2) = closest_points_triangles(ta, tb);
                if d2 < best.2 {
                    best = (pa, pb, d2);
                }
            }
        }
        (best.0, best.1)
    } else if !pick_a.face_triangles.is_empty() {
        let mut best = (pick_a.point_mm, f64::INFINITY);
        for &ta in &pick_a.face_triangles {
            let pa = closest_point_on_triangle(pick_b.point_mm, ta);
            let d2 = dist2_f64(pa, pick_b.point_mm);
            if d2 < best.1 {
                best = (pa, d2);
            }
        }
        (best.0, pick_b.point_mm)
    } else if !pick_b.face_triangles.is_empty() {
        let mut best = (pick_b.point_mm, f64::INFINITY);
        for &tb in &pick_b.face_triangles {
            let pb = closest_point_on_triangle(pick_a.point_mm, tb);
            let d2 = dist2_f64(pick_a.point_mm, pb);
            if d2 < best.1 {
                best = (pb, d2);
            }
        }
        (pick_a.point_mm, best.0)
    } else {
        (pick_a.point_mm, pick_b.point_mm)
    };

    let delta_mm = sub3_f64(witness_b_mm, witness_a_mm);
    let distance_mm = dot3_f64(delta_mm, delta_mm).sqrt();

    MeasureResult {
        pick_a,
        pick_b,
        witness_a_mm,
        witness_b_mm,
        distance_mm,
        delta_mm,
        parallel_planes,
    }
}

/// Interactive hover & click handler for Assembly 3D Measure mode (`D`).
/// Picks resolved ports, board faces/edges, or rendered `.sc` enclosure faces
/// using the unified X-Ray raycast priority rule and highlights hovered B-Rep faces.
fn handle_measure_interaction(
    ui: &egui::Ui,
    state: &mut AssemblyInspectorState,
    scene: &mut SceneController,
) -> bool {
    let Some(loaded) = state.loaded.as_ref() else {
        scene.viewport.set_hover(None);
        return false;
    };
    let (pointer_pos, primary_clicked, alt_held, any_down) = ui.input(|i| {
        (
            i.pointer.hover_pos(),
            i.pointer.primary_clicked(),
            i.modifiers.alt,
            i.pointer.any_down(),
        )
    });
    let Some(rect) = scene.viewport.rect() else {
        scene.viewport.set_hover(None);
        return false;
    };
    let Some(pointer) = pointer_pos.filter(|p| rect.contains(*p)) else {
        scene.viewport.set_hover(None);
        return false;
    };

    let explode = f64::from(state.explode_fraction.clamp(0.0, 1.0));
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();

    // 1. Check resolved ports within 14 pt if ports are shown (or close to pointer).
    let mut nearest_port: Option<(f32, ResolvedPort)> = None;
    for rp in loaded.resolved.all_resolved_ports(&loaded.spec, &refs) {
        let (bid, is_mech) = rp.port_ref.body_key();
        let mut origin = rp.origin_mm;
        origin[2] += body_explode_z(loaded, bid, is_mech, explode);
        let Some(screen) = scene.viewport.project_world_to_screen(origin) else {
            continue;
        };
        let dist = pointer.distance(screen);
        if dist <= 14.0 && nearest_port.as_ref().is_none_or(|(best, _)| dist < *best) {
            nearest_port = Some((dist, rp));
        }
    }

    if let Some((_, rp)) = nearest_port {
        scene.viewport.set_hover(None);
        state.hovered_port = Some(rp.port_ref.clone());
        if primary_clicked {
            let (body_id, is_mechanical) = rp.port_ref.body_key();
            let pick = MeasurePick {
                label: rp.port_ref.display_label(),
                body_id: body_id.to_owned(),
                is_mechanical,
                point_mm: rp.origin_mm,
                normal: rp.mating_axis,
                index_axis: rp.index_axis,
                is_planar: true,
                port_ref: rp.port_ref.clone(),
                face_triangles: Vec::new(),
            };
            state.record_measure_pick(pick);
            return true;
        }
        return false;
    }

    // 2. Raycast all surfaces under pointer using unified X-Ray priority.
    let hits = scene.viewport.surface_hits(pointer);
    let chosen = resolve_xray_surface_hit(&hits, alt_held, |_| false);
    if !any_down {
        scene.viewport.set_hover(chosen.map(|h| Hovered::Face {
            geometry: h.geometry,
            face: h.face,
        }));
    }

    if !primary_clicked {
        return false;
    }
    let Some(hit) = chosen else {
        return false;
    };

    if let Some(pick) = build_measure_pick_from_hit(loaded, scene, &hit, explode) {
        state.record_measure_pick(pick);
        return true;
    }
    false
}

/// Convert a viewport [`SurfaceHit`] on either a rendered `.sc` mechanical shell
/// or a child PCB body into an unexploded [`MeasurePick`] carrying a local
/// [`PortRef::FaceFrame`].
fn build_measure_pick_from_hit(
    loaded: &LoadedAssembly,
    scene: &SceneController,
    hit: &SurfaceHit,
    explode: f64,
) -> Option<MeasurePick> {
    // 1. Rendered `.sc` enclosure / mechanical shell face via shared `MechanicalPickTable`.
    if let Some(mech) = scene.mechanical_face_at(hit)
        && let MechanicalOwner::AssemblyMechanical { mechanical_id, .. } = mech.owner
        && let Some(rm) = loaded.resolved.mechanicals.get(&mechanical_id)
    {
        let inv_mech = invert_rigid_transform(&rm.transform);
        let local_origin = inv_mech.apply(mech.point_scene_mm);
        let local_normal = norm_f64(inv_mech.apply_vector(mech.normal_scene), [0.0, 0.0, 1.0]);
        let local_x = tangent_for_normal(local_normal);
        let frame = TransformSpec::from_frame(local_origin, local_normal, Some(local_x));
        let label = match &mech.face_name {
            Some(fn_) if !fn_.is_empty() => format!("{mechanical_id} · {} · {fn_}", mech.body_name),
            _ => format!(
                "{mechanical_id} · {} · face {}",
                mech.body_name, mech.face_index
            ),
        };
        let is_planar = matches!(
            mech.surface,
            Some(sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface::Plane { .. })
                | None
        );
        let ez = body_explode_z(loaded, &mechanical_id, true, explode);
        let face_triangles = scene
            .viewport
            .face_triangles(hit, 256)
            .into_iter()
            .map(|tri| tri.map(|p| [p[0], p[1], p[2] - ez]))
            .collect();
        return Some(MeasurePick {
            label,
            body_id: mechanical_id.clone(),
            is_mechanical: true,
            point_mm: mech.point_scene_mm,
            normal: mech.normal_scene,
            index_axis: tangent_for_normal(mech.normal_scene),
            is_planar,
            port_ref: PortRef::face_frame(
                mechanical_id,
                true,
                frame,
                Some(mech.body_name),
                mech.face_name,
            ),
            face_triangles,
        });
    }

    // 2. Child PCB board face via `AssemblyPickTable`.
    let pick_id = hit.item?;
    let member = scene.assembly_pick_table().member_of(pick_id)?;
    let AssemblyMemberRef::Board(board_id) = member else {
        return None;
    };
    let rb = loaded.resolved.boards.get(&board_id)?;
    let ez = body_explode_z(loaded, &board_id, false, explode);
    let point_unexploded = [hit.point[0], hit.point[1], hit.point[2] - ez];
    let normal_unexploded = norm_f64(hit.normal, [0.0, 0.0, 1.0]);
    let inv_board = invert_rigid_transform(&rb.transform);
    let local_origin = inv_board.apply(point_unexploded);
    let local_normal = norm_f64(inv_board.apply_vector(normal_unexploded), [0.0, 0.0, 1.0]);
    let local_x = tangent_for_normal(local_normal);
    let frame = TransformSpec::from_frame(local_origin, local_normal, Some(local_x));
    let body_name = match scene.assembly_pick_table().member_of(pick_id) {
        Some(AssemblyMemberRef::Board(b)) => Some(b),
        _ => None,
    };
    let face_tag = format!("face_{}", hit.face);
    let label = format!("{board_id} · face {}", hit.face);
    let face_triangles = scene
        .viewport
        .face_triangles(hit, 256)
        .into_iter()
        .map(|tri| tri.map(|p| [p[0], p[1], p[2] - ez]))
        .collect();
    Some(MeasurePick {
        label,
        body_id: board_id.clone(),
        is_mechanical: false,
        point_mm: point_unexploded,
        normal: normal_unexploded,
        index_axis: tangent_for_normal(normal_unexploded),
        is_planar: true,
        port_ref: PortRef::face_frame(board_id, false, frame, body_name, Some(face_tag)),
        face_triangles,
    })
}

/// Paint the projected 3D midpoint pill (`d = 12.40 mm · ΔX ... ΔY ... ΔZ ...`)
/// over the Assembly 3D viewport.
fn paint_measure_midpoint_pill(ui: &egui::Ui, scene: &SceneController, measure: &MeasureDimension) {
    let mid = [
        f64::from(measure.from_mm[0] + measure.to_mm[0]) * 0.5,
        f64::from(measure.from_mm[1] + measure.to_mm[1]) * 0.5,
        f64::from(measure.from_mm[2] + measure.to_mm[2]) * 0.5,
    ];
    let Some(pos) = scene.viewport.to_screen(mid) else {
        return;
    };
    let t = sparksmith_ui::theme::Tokens::get();
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(
        measure.label.clone(),
        egui::FontId::proportional(t.font_small),
        t.text,
    );
    let pad = egui::vec2(8.0, 4.0);
    let rect =
        egui::Rect::from_center_size(pos + egui::vec2(0.0, -14.0), galley.size() + pad * 2.0);
    painter.rect_filled(rect, t.radius_sm, t.toolbar);
    painter.rect_stroke(
        rect,
        t.radius_sm,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(56, 189, 248)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, t.text);
}

/// Inspector Measure readout card & "Convert to Driving Mate…" controls.
fn render_measure_panel(ui: &mut egui::Ui, state: &mut AssemblyInspectorState) {
    if let Some(pick_a) = &state.measure_pick_a {
        kit::value_row(ui, "From", &pick_a.label);
        kit::note(ui, "Click a second port, board face, or enclosure wall.");
        return;
    }
    let Some(res) = state.measure_result.clone() else {
        kit::note(
            ui,
            "Click two ports, board faces, or enclosure walls to measure (Alt picks front X-Ray wall).",
        );
        return;
    };

    kit::value_row(ui, "From", &res.pick_a.label);
    kit::value_row(ui, "To", &res.pick_b.label);
    kit::value_row(ui, "Distance", &format!("{:.3} mm", res.distance_mm));
    kit::value_row(
        ui,
        "ΔX / ΔY / ΔZ",
        &format!(
            "{:.3} / {:.3} / {:.3} mm",
            res.delta_mm[0].abs(),
            res.delta_mm[1].abs(),
            res.delta_mm[2].abs(),
        ),
    );

    let different_bodies = (res.pick_a.body_id.as_str(), res.pick_a.is_mechanical)
        != (res.pick_b.body_id.as_str(), res.pick_b.is_mechanical);

    kit::actions(ui, |ui| {
        if different_bodies
            && ui_kit::button(ui, "Convert to Driving Mate…", Button::Small).clicked()
        {
            state.measure_mate_draft.open = !state.measure_mate_draft.open;
        }
        if ui_kit::button(ui, "Clear", Button::Small).clicked() {
            state.measure_pick_a = None;
            state.measure_result = None;
            state.measure_mate_draft.open = false;
        }
    });

    if state.measure_mate_draft.open && different_bodies {
        let kind_choices = [
            (MateKind::PlanarFlush, "Planar Flush (3 DOF)".to_owned()),
            (MateKind::Rigid, "Rigid (0 DOF)".to_owned()),
        ];
        kit::choice_row(
            ui,
            "Mate kind",
            &mut state.measure_mate_draft.kind,
            &kind_choices,
        );
        kit::text_row(
            ui,
            "Offset (mm)",
            &mut state.measure_mate_draft.offset_mm_input,
        );

        let both_grounded = state.loaded.as_ref().is_some_and(|l| {
            let g_a = if res.pick_a.is_mechanical {
                l.spec
                    .linked_mechanicals
                    .iter()
                    .find(|m| m.id == res.pick_a.body_id)
                    .is_some_and(|m| m.grounded)
            } else {
                l.spec
                    .boards
                    .iter()
                    .find(|b| b.id == res.pick_a.body_id)
                    .is_some_and(|b| b.grounded)
            };
            let g_b = if res.pick_b.is_mechanical {
                l.spec
                    .linked_mechanicals
                    .iter()
                    .find(|m| m.id == res.pick_b.body_id)
                    .is_some_and(|m| m.grounded)
            } else {
                l.spec
                    .boards
                    .iter()
                    .find(|b| b.id == res.pick_b.body_id)
                    .is_some_and(|b| b.grounded)
            };
            g_a && g_b
        });
        if both_grounded {
            let move_choices = [
                (false, format!("Move {}", res.pick_b.body_id)),
                (true, format!("Move {}", res.pick_a.body_id)),
            ];
            kit::choice_row(
                ui,
                "Both grounded",
                &mut state.measure_mate_draft.move_body_a,
                &move_choices,
            );
        }

        let mut apply_mate = false;
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Apply Driving Mate", Button::Primary).clicked() {
                apply_mate = true;
            }
            if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                state.measure_mate_draft.open = false;
            }
        });
        if apply_mate {
            match state
                .measure_mate_draft
                .offset_mm_input
                .trim()
                .parse::<f64>()
            {
                Ok(offset_mm) => {
                    let kind = state.measure_mate_draft.kind;
                    let move_a = state.measure_mate_draft.move_body_a;
                    if let Err(err) =
                        state.convert_measurement_to_driving_mate(kind, offset_mm, move_a)
                    {
                        state.error = Some(err);
                    }
                }
                Err(_) => {
                    state.error = Some("Enter a valid numeric offset in millimetres.".into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::{
        AssemblyConnection, AssemblyMate, BoardEntry, MateKind, PortRef, TransformSpec,
        build_unified_bom_with_solver, check_assembly_with_solver,
    };
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use sparksmith_core::ids::PackageTerminalId;
    use sparksmith_core::library::port::{
        Keying, MatingPort, PortContact, PortFrame, PortGender, PortInterface, PortOrigin,
    };
    use sparksmith_core::units::{Angle, Nm, PointNm};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn attach_demo_ports(proj: &mut Project, gender: PortGender) -> TestResult {
        let Some(first_pkg) = proj.library.packages.first_mut() else {
            return Ok(());
        };
        let pitch = Nm::from_mm_f64_rounded(2.54)?;
        let t1 = first_pkg
            .definition
            .terminals
            .first()
            .map(|t| t.id)
            .unwrap_or(PackageTerminalId(1));
        let t2 = first_pkg
            .definition
            .terminals
            .get(1)
            .map(|t| t.id)
            .unwrap_or(PackageTerminalId(2));
        let port = MatingPort {
            name: "mate".into(),
            frame: PortFrame {
                origin_nm: [Nm::ZERO, Nm::ZERO, Nm::from_mm_f64_rounded(2.0)?],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::PinHeader {
                pitch_nm: pitch,
                row_pitch_nm: None,
                rows: 1,
                columns: 2,
                gender,
                shrouded: false,
                post_length_nm: None,
            },
            keying: Keying::Polarized,
            engagement_nm: Nm::from_mm_f64_rounded(2.0)?,
            keepout: None,
            contacts: vec![
                PortContact {
                    index: 1,
                    terminal: t1,
                    position_nm: [Nm::from_mm_f64_rounded(-1.27)?, Nm::ZERO, Nm::ZERO],
                    contact_side: None,
                },
                PortContact {
                    index: 2,
                    terminal: t2,
                    position_nm: [Nm::from_mm_f64_rounded(1.27)?, Nm::ZERO, Nm::ZERO],
                    contact_side: None,
                },
            ],
            external: false,
            origin: PortOrigin::Authored,
        };
        if !first_pkg.definition.ports.iter().any(|p| p.name == "mate") {
            first_pkg.definition.ports.push(port);
        }
        Ok(())
    }

    fn write_demo_board(path: &Path, name: &str, w_mm: f64, h_mm: f64) -> TestResult {
        write_demo_board_with_gender(path, name, w_mm, h_mm, PortGender::Male)
    }

    fn write_demo_board_with_gender(
        path: &Path,
        name: &str,
        w_mm: f64,
        h_mm: f64,
        gender: PortGender,
    ) -> TestResult {
        let mut proj = Engine::demo()?.project().clone();
        proj.name = name.into();
        proj.board_size = PointNm::from_mm_f64_rounded([w_mm, h_mm])?;
        attach_demo_ports(&mut proj, gender)?;
        sparksmith_io::persistence::write_project(
            path,
            &EditorFile {
                version: FILE_VERSION,
                project: proj,
                drafts: Default::default(),
            },
        )?;
        Ok(())
    }

    fn write_clean_board(path: &Path, name: &str, w_mm: f64, h_mm: f64) -> TestResult {
        let mut proj = Engine::default().project().clone();
        proj.name = name.into();
        proj.board_size = PointNm::from_mm_f64_rounded([w_mm, h_mm])?;
        proj.rules.profile = Some(sparksmith_core::rules::fixtures::prototype()?);
        sparksmith_io::persistence::write_project(
            path,
            &EditorFile {
                version: FILE_VERSION,
                project: proj,
                drafts: Default::default(),
            },
        )?;
        Ok(())
    }

    #[test]
    fn assembly_inspector_loads_exports_bom_m2_panel_and_glb() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("ui.sparksmith");
        let asm_path = dir.path().join("system.sparksmith-asm.json");
        let out_dir = dir.path().join("out");

        write_clean_board(&p1, "Mainboard", 50.0, 40.0)?;
        write_clean_board(&p2, "UI Board", 30.0, 20.0)?;

        let mut spec = AssemblySpec::new(
            "sensor-rig",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Mainboard".into()),
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("main.sparksmith".into()),
                    grounded: true,
                    initial_pose: TransformSpec::identity(),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "ui".into(),
                    title: Some("UI Board".into()),
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("ui.sparksmith".into()),
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        spec.description = Some("Mainboard + UI daughterboard".into());
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

        let mut state = AssemblyInspectorState {
            open: true,
            ..Default::default()
        };
        state.load_manifest(asm_path)?;
        assert!(state.loaded.is_some());

        let bom_files = state.export_unified_bom(&out_dir)?;
        assert!(!bom_files.is_empty());
        assert!(out_dir.join("unified-bom.csv").is_file());

        // M2 stale-plan check: preview, then change depanel preference -> stale & refused!
        let _ = state.preview_mixed_panel()?;
        assert!(!state.panel_plan_is_stale());
        state.panel_prefer = AssemblyPanelPrefer::VScore;
        assert!(state.panel_plan_is_stale());
        assert!(state.export_mixed_panel(&out_dir).is_err());

        // Re-preview under new preference -> fresh & staged export succeeds!
        let _ = state.preview_mixed_panel()?;
        assert!(!state.panel_plan_is_stale());
        let panel_files = state.export_mixed_panel(&out_dir)?;
        assert!(!panel_files.is_empty());
        assert!(
            !out_dir
                .join("sensor-rig-mixed-panel/sensor-rig-odb.tgz")
                .exists(),
            "ODB++ export is temporarily disabled by default in v0.3.5"
        );
        assert!(
            out_dir
                .join("sensor-rig-mixed-panel/sensor-rig-bom.csv")
                .is_file()
        );

        // 3D Assembly .glb export
        let glb_path = state.export_assembly_glb_to(&out_dir)?;
        assert!(glb_path.is_file());
        let glb_bytes = std::fs::read(&glb_path)?;
        assert!(glb_bytes.starts_with(b"glTF"));

        // Exercise all 4 UI tabs in headless egui without panicking.
        let ctx = egui::Context::default();
        for tab in [
            AssemblyTab::BoardsMates,
            AssemblyTab::Interconnects,
            AssemblyTab::Erc3d,
            AssemblyTab::BomPanel,
        ] {
            state.tab = tab;
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                assembly_window_ui(ui.ctx(), &mut state);
            });
        }
        Ok(())
    }

    #[test]
    fn assembly_gui_authoring_mates_interconnects_save_and_harness_sc_export() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("controller.sparksmith");
        let p2 = dir.path().join("sensor.sparksmith");
        let asm_path = dir.path().join("authored.sparksmith-asm.json");
        let out_dir = dir.path().join("exports");

        write_demo_board_with_gender(&p1, "Controller", 45.0, 35.0, PortGender::Male)?;
        write_demo_board_with_gender(&p2, "Sensor", 30.0, 25.0, PortGender::Female)?;

        let mut state = AssemblyInspectorState {
            open: true,
            ..Default::default()
        };
        state.new_assembly("authored-rig");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;

        // Discover real placed designators on the demo boards so mate + wire harness resolve cleanly.
        let (conn1, conn2) = {
            let loaded = state.loaded.as_ref().ok_or("missing loaded assembly")?;
            let c1 = board_connector_designators(loaded.projects.get(&b1))
                .into_iter()
                .next()
                .ok_or("no component on b1")?;
            let c2 = board_connector_designators(loaded.projects.get(&b2))
                .into_iter()
                .next()
                .ok_or("no component on b2")?;
            (c1, c2)
        };

        // Add a Rigid port-to-port mate with a 12 mm axial offset.
        state.add_board_mate(
            &b2,
            AssemblyMate {
                id: "M1".into(),
                port_a: PortRef::Component {
                    board: b1.clone(),
                    designator: conn1.clone(),
                    port: "mate".into(),
                },
                port_b: PortRef::Component {
                    board: b2.clone(),
                    designator: conn2.clone(),
                    port: "mate".into(),
                },
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::ZERO,
                offset_nm: Nm::new(12_000_000)?,
                suppressed: false,
            },
        )?;

        // Add Wire Harness (JST jumper cable) interconnect
        let harness = AssemblyConnection::CableHarness {
            id: "jst-link".into(),
            name: "JST Power & Signal".into(),
            wires: vec![
                HarnessWire {
                    wire_id: "W1".into(),
                    from_port: PortRef::Component {
                        board: b1.clone(),
                        designator: conn1.clone(),
                        port: "mate".into(),
                    },
                    from_pin: "1".into(),
                    to_port: PortRef::Component {
                        board: b2.clone(),
                        designator: conn2.clone(),
                        port: "mate".into(),
                    },
                    to_pin: "1".into(),
                    awg: 26,
                    color: "RED".into(),
                    signal_hint: None,
                    waypoints_override_nm: None,
                    conductor_kind: ConductorKind::DiscreteWire,
                },
                HarnessWire {
                    wire_id: "W2".into(),
                    from_port: PortRef::Component {
                        board: b1.clone(),
                        designator: conn1.clone(),
                        port: "mate".into(),
                    },
                    from_pin: "2".into(),
                    to_port: PortRef::Component {
                        board: b2.clone(),
                        designator: conn2.clone(),
                        port: "mate".into(),
                    },
                    to_pin: "2".into(),
                    awg: 26,
                    color: "BLK".into(),
                    signal_hint: None,
                    waypoints_override_nm: None,
                    conductor_kind: ConductorKind::DiscreteWire,
                },
            ],
            waypoints_nm: Vec::new(),
            extra_termination_length_nm: Nm::new(10_000_000)?,
            sleeve: Some("PET 3mm".into()),
            isolated: false,
        };
        state.upsert_connection(None, harness)?;

        // Save authored v2 manifest & verify round-trip reload
        let saved = state.save_manifest(Some(asm_path.clone()))?;
        assert_eq!(saved, asm_path);

        // Export Wire Harness .sc via SolidCraft
        let sc_path = state.export_wire_harness_sc_to(&out_dir)?;
        assert!(sc_path.is_file());

        // Exercise interactive forms in headless egui
        let ctx = egui::Context::default();
        if let Some(loaded) = &state.loaded {
            state.ic_editor = Some(InterconnectEditorDraft::new_default(
                loaded,
                InterconnectKindChoice::FfcRibbon,
            ));
        }
        state.tab = AssemblyTab::Interconnects;
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            assembly_window_ui(ui.ctx(), &mut state);
        });

        // Reload saved manifest cleanly
        state.load_manifest(asm_path)?;
        let reloaded = state.loaded.as_ref().ok_or("reloaded missing")?;
        assert_eq!(reloaded.spec.boards.len(), 2);
        assert_eq!(reloaded.spec.mates.len(), 1);
        assert_eq!(reloaded.spec.connections.len(), 1);
        Ok(())
    }

    #[test]
    fn explode_xray_aabb_gizmo_and_erc_hop_trace_work_end_to_end() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("daughter.sparksmith");
        write_demo_board(&p1, "Main", 45.0, 35.0)?;
        write_demo_board(&p2, "Daughter", 30.0, 25.0)?;

        let mut state = AssemblyInspectorState {
            workspace_active: true,
            ..Default::default()
        };
        state.new_assembly("rig-3d");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;

        // Move b2 into collision with b1 via explicit pose so collision AABB overlay triggers.
        state.apply_board_pose(&b2, true, TransformSpec::identity())?;
        let loaded = state.loaded.as_ref().ok_or("loaded")?;
        assert!(
            !loaded.report.passed(),
            "overlapping boards must trigger collision error"
        );
        let (pill_level, pill_text) = verification_pill_status(
            loaded.spec.boards.len(),
            loaded.report.errors().count(),
            loaded.report.warnings().count(),
            loaded.report.passed(),
            loaded.dirty,
        );
        assert_eq!(pill_level, Some(Level::Error));
        assert!(pill_text.starts_with("FAIL"));

        // Verify live 3D overlay carries collision AABB + gizmo.
        state.selected_member = Some(AssemblyMemberRef::Board(b2.clone()));
        state.gizmo_mode = GizmoMode::Translate;
        state.show_collision_aabbs = true;
        state.explode_fraction = 0.5;
        state.mechanical_mode = MechanicalDisplayMode::XRay;
        let overlay = state.build_overlay();
        assert!(!overlay.collisions.is_empty());
        assert!(overlay.gizmo.is_some());

        // Gizmo translate along Z separates the boards cleanly.
        state.apply_gizmo_delta(&b2, GizmoAxis::Z, 12.0)?;
        let scene_input = state.build_scene_input().ok_or("scene input")?;
        assert!((scene_input.display.explode_fraction - 0.5).abs() < 1e-4);
        assert_eq!(
            scene_input.display.mechanical_mode,
            MechanicalDisplayMode::XRay
        );

        // Verify canonical hop trace formatting.
        let hop = CrossBoardHop {
            from_board: "main".into(),
            from_connector: "J1".into(),
            from_pin: "3".into(),
            from_net: "SPI_MOSI".into(),
            interconnect_id: "ffc1".into(),
            interconnect_summary: "Straight, 45.0 mm".into(),
            to_board: "daughter".into(),
            to_connector: "J2".into(),
            to_pin: "3".into(),
            to_net: "SPI_MOSI".into(),
            pin_flipped: false,
            missing_return_path: false,
        };
        assert_eq!(
            hop.format_trace(),
            "main:J1.3 (SPI_MOSI) ──[ffc1: Straight, 45.0 mm]──> daughter:J2.3 (SPI_MOSI)"
        );

        // Missing pinned board blocks sync cleanly.
        if let Some(loaded_mut) = state.loaded.as_mut() {
            loaded_mut.board_statuses.insert(
                b1.clone(),
                BoardReferenceStatus::Missing {
                    reason: format!("Board '{b1}' missing from workspace"),
                },
            );
        }
        assert_eq!(state.missing_or_stale_boards().len(), 1);

        // Render full Assembly workspace canvas headless without panicking.
        let ctx = egui::Context::default();
        let mut scene = SceneController::new(ctx.clone(), crate::viewport::Viewport::detached());
        state.hub_notes.push(AssemblyNotePin {
            note_id: 1,
            assembly_id: None,
            assembly_rev: None,
            node_key: format!("pcb__{b2}"),
            local_pos_mm: [5.0, 5.0, 1.0],
            normal_dir: [0.0, 0.0, 1.0],
            author: "alice@acme.com".into(),
            body: "Check connector clearance".into(),
            resolved: false,
        });
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            assembly_workspace_canvas_ui(ui, &mut state, &mut scene);
        });
        Ok(())
    }

    #[test]
    fn assembly_selection_persistence_undo_and_reopen_across_two_assemblies() -> TestResult {
        use crate::app::workspace::ProjectWorkspace;
        use sparksmith_core::format::{AssemblyManifestEntry, PreservedEntry};

        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let saved_path = dir.path().join("dual-asm.sparksmith");

        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);
        let (sensor_slug, _) = ws.add_board(
            "Sensor Board",
            Some("sensor"),
            &mut engine,
            Default::default(),
        )?;
        assert_eq!(sensor_slug, "sensor");

        let asm1_spec = AssemblySpec::new(
            "Assembly One",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("B1".into()),
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::identity(),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-a".into(),
                    title: Some("Sensor A".into()),
                    prefix: Some("B2".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(80_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        let asm2_spec = AssemblySpec::new(
            "Assembly Two",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("B1".into()),
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::identity(),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-b".into(),
                    title: Some("Sensor B".into()),
                    prefix: Some("B2".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(120_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        ws.assemblies = vec![
            AssemblyManifestEntry {
                id: "asm-1".into(),
                name: "Assembly One".into(),
                path: "assemblies/asm-1.sparksmith-asm.json".into(),
            },
            AssemblyManifestEntry {
                id: "asm-2".into(),
                name: "Assembly Two".into(),
                path: "assemblies/asm-2.sparksmith-asm.json".into(),
            },
        ];
        ws.extra_entries.insert(
            "assemblies/asm-1.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec_pretty(&asm1_spec)?)),
        );
        ws.extra_entries.insert(
            "assemblies/asm-2.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec_pretty(&asm2_spec)?)),
        );

        // Select Assembly #2 of 2 -> must open Assembly #2, NOT Assembly #1!
        let mut state = AssemblyInspectorState::default();
        state.select_workspace_assembly("asm-2");
        state.sync_from_workspace(&ws, &engine, 1);
        let loaded = state.loaded.as_ref().ok_or("asm-2 not loaded")?;
        assert_eq!(loaded.spec.name, "Assembly Two");
        assert!(loaded.spec.board("sensor-b").is_some());
        assert!(loaded.spec.board("sensor-a").is_none());

        // Move sensor-b in Assembly #2, commit to workspace, verify undo/redo & view-switch persistence!
        state.apply_board_pose(
            "sensor-b",
            true,
            TransformSpec::new(
                [
                    Nm::new(145_000_000)?,
                    Nm::new(25_000_000)?,
                    Nm::new(10_000_000)?,
                ],
                [Angle::ZERO; 3],
            ),
        )?;
        assert!(state.can_undo());
        assert!(state.commit_to_workspace(&mut ws, &engine, 1)?);
        assert!(ws.structure_dirty);

        // Undo -> returns to 120 mm; Redo -> returns to 145 mm!
        assert!(state.undo()?.is_some());
        let after_undo = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-b"))
            .ok_or("sensor-b after undo")?
            .transform
            .translation;
        assert!((after_undo[0] - 120.0).abs() < 1e-3);

        assert!(state.redo()?.is_some());
        assert!(state.commit_to_workspace(&mut ws, &engine, 1)?);

        // Simulate view switch (bump workspace generation and re-sync): edit MUST persist!
        ws.generation += 1;
        state.sync_from_workspace(&ws, &engine, 1);
        let after_switch = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-b"))
            .ok_or("sensor-b after switch")?
            .transform
            .translation;
        assert!((after_switch[0] - 145.0).abs() < 1e-3);
        assert!((after_switch[1] - 25.0).abs() < 1e-3);
        assert!((after_switch[2] - 10.0).abs() < 1e-3);

        // Save multi-board file to disk and reopen -> BOTH assemblies preserve their exact state!
        let multi = ws.to_multi_board_file(&engine);
        sparksmith_io::persistence::write_multi_board_project(&saved_path, &multi)?;
        let reopened = sparksmith_io::persistence::read_multi_board_project(&saved_path)?;
        let dk = engine.project().stackup.dk_estimates.0.clone();
        let (ws2, eng2) = ProjectWorkspace::from_multi_board(reopened, None, false, None, &dk)?;

        let mut state2 = AssemblyInspectorState::default();
        state2.select_workspace_assembly("asm-2");
        state2.sync_from_workspace(&ws2, &eng2, 2);
        let reopened_pos = state2
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-b"))
            .ok_or("reopened sensor-b")?
            .transform
            .translation;
        assert!((reopened_pos[0] - 145.0).abs() < 1e-3);
        assert!((reopened_pos[1] - 25.0).abs() < 1e-3);

        // Assembly #1 must still be intact at 80 mm!
        state2.select_workspace_assembly("asm-1");
        state2.sync_from_workspace(&ws2, &eng2, 2);
        let asm1_pos = state2
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-a"))
            .ok_or("reopened sensor-a")?
            .transform
            .translation;
        assert!((asm1_pos[0] - 80.0).abs() < 1e-3);

        // Corrupt asm-2 JSON must FAIL explicitly (NEVER silently fall back to asm-1!).
        let mut corrupt_ws = ws2;
        corrupt_ws.extra_entries.insert(
            "assemblies/asm-2.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(b"{ not valid json".to_vec())),
        );
        let mut state3 = AssemblyInspectorState::default();
        state3.select_workspace_assembly("asm-2");
        state3.sync_from_workspace(&corrupt_ws, &eng2, 3);
        assert!(state3.loaded.is_none());
        assert!(
            state3
                .error
                .as_deref()
                .is_some_and(|e| e.contains("asm-2") && e.contains("parse")),
            "expected explicit parse error, got: {:?}",
            state3.error
        );
        Ok(())
    }

    #[test]
    fn occurrence_to_board_return_and_multi_placement_move_isolation() -> TestResult {
        use crate::app::workspace::ProjectWorkspace;
        use sparksmith_core::format::{AssemblyManifestEntry, PreservedEntry};

        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);
        let _ = ws.add_board("Sensor", Some("sensor"), &mut engine, Default::default())?;

        // Two placements (`sensor-left`, `sensor-right`) referencing the SAME `board_id: "sensor"`.
        let spec = AssemblySpec::new(
            "multi-sensor",
            vec![
                BoardEntry {
                    id: "ctrl".into(),
                    title: Some("Controller".into()),
                    prefix: Some("B1".into()),
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::identity(),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-left".into(),
                    title: Some("Sensor Left".into()),
                    prefix: Some("S1".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-right".into(),
                    title: Some("Sensor Right".into()),
                    prefix: Some("S2".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(140_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        ws.assemblies.push(AssemblyManifestEntry {
            id: "multi-sensor".into(),
            name: "Multi Sensor".into(),
            path: "assemblies/multi-sensor.sparksmith-asm.json".into(),
        });
        ws.extra_entries.insert(
            "assemblies/multi-sensor.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec_pretty(&spec)?)),
        );

        let mut state = AssemblyInspectorState::default();
        state.select_workspace_assembly("multi-sensor");
        state.sync_from_workspace(&ws, &engine, 1);

        // Return to board resolves `occurrence_id -> board_id` ("sensor-right" -> "sensor").
        state.selected_member = Some(AssemblyMemberRef::Board("sensor-right".into()));
        state.on_ribbon_tool("asm-edit-board");
        let actions = state.take_actions();
        assert_eq!(
            actions,
            vec![AssemblyUiAction::ReturnToBoard("sensor".into())]
        );

        // Pin a 3D note on `sensor-left`, move ONLY `sensor-right`, and verify `sensor-left`'s
        // transform AND its 3D note world coordinates are completely untouched!
        let note_on_left = AssemblyNotePin {
            note_id: 42,
            assembly_id: Some("multi-sensor".into()),
            assembly_rev: Some(1),
            node_key: "pcb__sensor-left".into(),
            local_pos_mm: [5.0, 4.0, 1.6],
            normal_dir: [0.0, 0.0, 1.0],
            author: "alice@acme.com".into(),
            body: "Check left sensor clearance".into(),
            resolved: false,
        };
        let before_left_pos = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-left"))
            .ok_or("sensor-left")?
            .transform;
        let before_note_world =
            resolve_note_world_mm(state.loaded.as_ref().ok_or("loaded")?, &note_on_left, 0.0);

        state.gizmo_mode = GizmoMode::Translate;
        state.apply_gizmo_delta("sensor-right", GizmoAxis::Y, 35.0)?;

        let after_left_pos = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-left"))
            .ok_or("sensor-left after")?
            .transform;
        let after_right_pos = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get("sensor-right"))
            .ok_or("sensor-right after")?
            .transform;
        let after_note_world = resolve_note_world_mm(
            state.loaded.as_ref().ok_or("loaded after")?,
            &note_on_left,
            0.0,
        );

        assert_eq!(before_left_pos.translation, after_left_pos.translation);
        assert_eq!(before_note_world, after_note_world);
        assert!((after_right_pos.translation[1] - 35.0).abs() < 1e-3);
        Ok(())
    }

    #[test]
    fn mated_board_gizmo_requires_explicit_detach_and_preserves_3d_rotation() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("base.sparksmith");
        let p2 = dir.path().join("mezz.sparksmith");
        write_demo_board_with_gender(&p1, "Base", 50.0, 40.0, PortGender::Male)?;
        write_demo_board_with_gender(&p2, "Mezzanine", 30.0, 25.0, PortGender::Female)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("mated-rig");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;

        let (conn1, conn2) = {
            let loaded = state.loaded.as_ref().ok_or("loaded")?;
            let c1 = board_connector_designators(loaded.projects.get(&b1))
                .into_iter()
                .next()
                .ok_or("no conn1")?;
            let c2 = board_connector_designators(loaded.projects.get(&b2))
                .into_iter()
                .next()
                .ok_or("no conn2")?;
            (c1, c2)
        };

        // Create a face-to-face Rigid port mate with 90° clocking (non-trivial 3D rotation!).
        state.add_board_mate(
            &b2,
            AssemblyMate {
                id: "M_MEZZ".into(),
                port_a: PortRef::Component {
                    board: b1,
                    designator: conn1,
                    port: "mate".into(),
                },
                port_b: PortRef::Component {
                    board: b2.clone(),
                    designator: conn2,
                    port: "mate".into(),
                },
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::from_degrees_f64_rounded(90.0)?,
                offset_nm: Nm::new(10_000_000)?,
                suppressed: false,
            },
        )?;

        let mated_tf = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get(&b2))
            .ok_or("mated tf")?
            .transform;

        // Gizmo drag while mated MUST be refused without altering the mate or zeroing rotation!
        state.gizmo_mode = GizmoMode::Translate;
        let refused = state.apply_gizmo_delta(&b2, GizmoAxis::X, 5.0);
        assert!(refused.is_err());
        assert!(
            refused.err().unwrap_or_default().contains("Detach mate"),
            "refusal should instruct user to Detach mate"
        );
        assert!(
            state
                .loaded
                .as_ref()
                .is_some_and(|l| board_is_mated(&l.spec, &b2))
        );

        // Explicit Detach mate converts to grounded explicit pose preserving BOTH translation AND rotation matrix!
        state.detach_board_mate(&b2)?;
        assert!(
            state
                .loaded
                .as_ref()
                .is_some_and(|l| !board_is_mated(&l.spec, &b2))
        );
        let detached_tf = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get(&b2))
            .ok_or("detached tf")?
            .transform;
        for i in 0..3 {
            assert!(
                (mated_tf.translation[i] - detached_tf.translation[i]).abs() < 1e-3,
                "translation mismatch axis {i}"
            );
            for j in 0..3 {
                assert!(
                    (mated_tf.rotation[i][j] - detached_tf.rotation[i][j]).abs() < 1e-4,
                    "rotation mismatch [{i}][{j}]: before={} after={}",
                    mated_tf.rotation[i][j],
                    detached_tf.rotation[i][j]
                );
            }
        }

        // Now gizmo drag succeeds and preserves the detached 3D rotation!
        state.apply_gizmo_delta(&b2, GizmoAxis::X, 5.0)?;
        let moved_tf = state
            .loaded
            .as_ref()
            .and_then(|l| l.resolved.boards.get(&b2))
            .ok_or("moved tf")?
            .transform;
        assert!((moved_tf.translation[0] - (mated_tf.translation[0] + 5.0)).abs() < 1e-3);
        for i in 0..3 {
            for j in 0..3 {
                assert!(
                    (mated_tf.rotation[i][j] - moved_tf.rotation[i][j]).abs() < 1e-4,
                    "rotation lost during translate [{i}][{j}]"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn missing_board_and_solver_failure_refuse_bom_export_without_clobbering_existing_output()
    -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("sub.sparksmith");
        let out_dir = dir.path().join("out");
        write_demo_board(&p1, "Main", 45.0, 35.0)?;
        write_demo_board(&p2, "Sub", 30.0, 25.0)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("release-guard");
        let b1 = state.add_board_from_path(p1)?;
        let _b2 = state.add_board_from_path(p2)?;

        // First produce a valid BOM output on disk.
        let files = state.export_unified_bom(&out_dir)?;
        assert!(!files.is_empty());
        let bom_path = out_dir.join("unified-bom.csv");
        let valid_bom_bytes = std::fs::read(&bom_path)?;
        assert!(!valid_bom_bytes.is_empty());

        // Mark b1 missing -> export_unified_bom, preview_mixed_panel, export_assembly_glb_to
        // MUST all fail closed and leave the existing valid BOM on disk untouched!
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.board_statuses.insert(
                b1.clone(),
                BoardReferenceStatus::Missing {
                    reason: format!("Pinned board '{b1}' is missing."),
                },
            );
            loaded.unified_bom = empty_unified_bom();
        }
        assert!(state.export_unified_bom(&out_dir).is_err());
        assert!(state.preview_mixed_panel().is_err());
        assert!(state.export_mixed_panel(&out_dir).is_err());
        assert!(state.export_assembly_glb_to(&out_dir).is_err());
        assert_eq!(
            std::fs::read(&bom_path)?,
            valid_bom_bytes,
            "failed BOM export must never overwrite existing valid BOM"
        );

        // Also verify solver error blocks export even when board statuses are current.
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.board_statuses.insert(
                b1,
                BoardReferenceStatus::Current {
                    revision_hash: "ok".into(),
                },
            );
            loaded.solve_error = Some("cyclic mate dependency".into());
        }
        let solve_err = state
            .export_unified_bom(&out_dir)
            .err()
            .ok_or("expected solve_error refusal")?;
        assert!(solve_err.contains("cyclic mate dependency"));
        assert_eq!(std::fs::read(&bom_path)?, valid_bom_bytes);
        Ok(())
    }

    #[test]
    fn document_reset_clears_project_a_scene_notes_and_destination() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("proj_a.sparksmith");
        write_demo_board(&p1, "Project A", 40.0, 30.0)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("project-a-asm");
        let _ = state.add_board_from_path(p1)?;
        state.active_assembly_id = Some("asm-a".into());
        state.workspace_active = true;
        state.open = true;
        state.hub_project_input = "acme/project-a".into();
        state.last_hub_assembly_rev = Some(9);
        state.hub_sync_warning = Some("old warning".into());
        state.hub_notes.push(AssemblyNotePin {
            note_id: 1,
            assembly_id: Some("asm-a".into()),
            assembly_rev: Some(9),
            node_key: "pcb__board-1".into(),
            local_pos_mm: [1.0, 2.0, 3.0],
            normal_dir: [0.0, 0.0, 1.0],
            author: "alice@acme.com".into(),
            body: "Project A note".into(),
            resolved: false,
        });

        state.reset_for_document();
        assert!(state.loaded.is_none());
        assert!(state.active_assembly_id.is_none());
        assert!(!state.workspace_active);
        assert!(!state.open);
        assert!(state.hub_project_input.is_empty());
        assert!(state.hub_notes.is_empty());
        assert!(state.last_hub_assembly_rev.is_none());
        assert!(state.hub_sync_warning.is_none());
        assert!(!state.can_undo());
        Ok(())
    }

    #[test]
    fn approve_net_name_mismatch_adds_net_bridge_commits_to_workspace_and_clears_warning()
    -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();

        let make_board =
            |net_name: &str, gender: PortGender| -> Result<Project, Box<dyn std::error::Error>> {
                let mut proj = Engine::demo()?.project().clone();
                attach_demo_ports(&mut proj, gender)?;
                if let Some(net) = proj.nets.first_mut() {
                    net.name = net_name.to_owned();
                }
                Ok(proj)
            };

        let proj_a = make_board("SPI1_MOSI", PortGender::Male)?;
        let proj_b = make_board("LCD_DIN", PortGender::Female)?;
        let desig_a = proj_a
            .instances
            .first()
            .map(|i| i.designator.clone())
            .ok_or("board a instance")?;
        let desig_b = proj_b
            .instances
            .first()
            .map(|i| i.designator.clone())
            .ok_or("board b instance")?;

        let mut spec = AssemblySpec::new(
            "bridge-test",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: None,
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "ui".into(),
                    title: None,
                    prefix: None,
                    board_id: Some("ui".into()),
                    project_path: None,
                    grounded: false,
                    initial_pose: TransformSpec::new(
                        [Nm::ZERO, Nm::ZERO, Nm::from_mm_f64_rounded(12.0)?],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        spec.connections.push(AssemblyConnection::DirectMate {
            id: "b2b_1".into(),
            port_a: PortRef::component("main", &desig_a, "mate"),
            port_b: PortRef::component("ui", &desig_b, "mate"),
            pin_map: PinMapMode::OneToOne,
            isolated: false,
        });

        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), proj_a.clone());
        projects.insert("ui".to_owned(), proj_b.clone());
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        let resolved =
            ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
        let report = check_assembly_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
        let unified_bom = build_unified_bom_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;

        let mismatch = report
            .findings
            .iter()
            .find(|f| f.code == "assembly.net_name_mismatch")
            .cloned()
            .ok_or("expected assembly.net_name_mismatch warning before approval")?;

        let mut state = AssemblyInspectorState {
            active_assembly_id: Some("bridge-test".into()),
            loaded: Some(LoadedAssembly {
                path: None, // workspace-backed
                spec,
                projects,
                drafts: BTreeMap::new(),
                board_revisions: BTreeMap::new(),
                board_statuses: BTreeMap::new(),
                solve_error: None,
                resolved,
                report,
                unified_bom,
                dirty: false,
            }),
            ..AssemblyInspectorState::default()
        };

        // 1. Clicking "Approve as Net Bridge" adds the NetBridge and clears the warning!
        let bridge_id = state.approve_net_name_mismatch(&mismatch, None)?;
        let loaded = state.loaded.as_ref().ok_or("loaded")?;
        assert!(
            loaded.spec.net_bridges.iter().any(|b| b.id == bridge_id),
            "approved NetBridge must be added to spec.net_bridges"
        );
        assert!(
            !loaded
                .report
                .findings
                .iter()
                .any(|f| f.code == "assembly.net_name_mismatch" && f.message == mismatch.message),
            "approved net_name_mismatch warning must clear immediately"
        );

        // 2. Workspace commit writes the updated spec (including NetBridge) into ProjectWorkspace!
        let engine = Engine::demo()?;
        let mut ws = crate::app::workspace::ProjectWorkspace::single_from_engine(&engine);
        ws.assemblies
            .push(sparksmith_core::model::container::AssemblyManifestEntry {
                id: "bridge-test".into(),
                name: "bridge-test".into(),
                path: "assemblies/bridge-test.json".into(),
            });
        let committed = state.commit_to_workspace(&mut ws, &engine, 1)?;
        assert!(
            committed,
            "approve quick-fix must schedule workspace commit"
        );
        assert!(ws.structure_dirty);
        let preserved = ws
            .extra_entries
            .get("assemblies/bridge-test.json")
            .ok_or("saved assembly entry")?;
        let sparksmith_core::format::PreservedEntry::Text(bytes) = preserved else {
            return Err("expected text assembly JSON".into());
        };
        let saved: AssemblySpec = serde_json::from_slice(bytes.as_ref())?;
        assert!(saved.net_bridges.iter().any(|b| b.id == bridge_id));
        Ok(())
    }

    /// Track G2 headless integration test:
    /// - Real `.sc` enclosure file loads evaluated B-Rep meshes (cached across repacks)
    ///   AND real SolidCraft `NamedOrigin`s wired into `ResolvedAssembly::solve_with`.
    /// - Interactive 3D Measure computes exact Euclidean distance + `ΔX/ΔY/ΔZ` + overlay pill.
    /// - "Convert to Driving Mate…" pushes a `PortRef::FaceFrame` `PlanarFlush` mate
    ///   solved cleanly via `SolidCraftAssemblySolver`.
    #[test]
    fn assembly_3d_measure_real_sc_enclosure_and_convert_to_driving_mate()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assembly::LinkedMechanicalRef;
        use sparksmith_solidcraft::linked_design::LinkedDesign;

        let dir = tempfile::tempdir()?;
        let sc_path = dir.path().join("housing.solidcraft");
        let mut sc = LinkedDesign::new("Housing")?;
        sc.solid_box("Shell", [0.0, 0.0, 0.0], [60.0, 40.0, 20.0])?;
        sc.add_named_origin(
            "housing.boss_top",
            [10.0, 10.0, 20.0],
            [0.0, 0.0, -1.0],
            Some([1.0, 0.0, 0.0]),
        )?;
        let write_sc = |target: &str,
                        write: &mut dyn FnMut(&str) -> sparksmith_solidcraft::Result<()>|
         -> sparksmith_solidcraft::Result<()> { write(target) };
        let sc_str = sc_path.to_str().ok_or("non-utf8 sc path")?;
        sc.save(sparksmith_solidcraft::native::files::NewFile::new(
            sc_str, &write_sc,
        ))?;

        let project = Engine::demo()?.project().clone();
        let mut spec = AssemblySpec::new(
            "MeasureDrivingMate",
            vec![BoardEntry {
                id: "main".into(),
                title: Some("Main PCB".into()),
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                substrate: BoardSubstrate::Rigid,
                thickness_override_nm: None,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        spec.linked_mechanicals.push(LinkedMechanicalRef {
            id: "housing".into(),
            mechanical_id: None,
            design_path: Some(sc_path.to_string_lossy().into_owned()),
            name: Some("Housing".into()),
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            default_opacity: Some(35),
            inner_bounds_nm: None,
        });

        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), project);
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();

        let mut cache = MechanicalDesignCache::default();
        let (resolved, report, unified_bom) = solve_assembly_with_options(
            &spec,
            &refs,
            Some(dir.path()),
            &BTreeMap::new(),
            &[],
            &mut cache,
            AssemblyCheckOptions::default(),
        )?;
        assert_eq!(cache.len(), 1, ".sc design must be cached after solve");

        // 1. Real SolidCraft NamedOrigin resolves through `PortRef::Mechanical`!
        let origin_port =
            resolved.resolve_port(&PortRef::mechanical("housing", "housing.boss_top"), &refs)?;
        assert!((origin_port.origin_mm[0] - 10.0).abs() < 1e-4);
        assert!((origin_port.origin_mm[2] - 20.0).abs() < 1e-4);

        let mut state = AssemblyInspectorState {
            loaded: Some(LoadedAssembly {
                path: Some(dir.path().join("asm.sparksmith-asm.json")),
                dirty: false,
                spec,
                projects,
                drafts: BTreeMap::new(),
                board_revisions: BTreeMap::new(),
                board_statuses: BTreeMap::new(),
                solve_error: None,
                resolved,
                report,
                unified_bom,
            }),
            mechanical_cache: cache,
            ..AssemblyInspectorState::default()
        };

        // 2. Scene input carries real `.sc` path (not AABB box fallback) and 3-state display mode.
        let scene_input = state.build_scene_input().ok_or("scene input")?;
        assert_eq!(scene_input.mechanicals.len(), 1);
        assert_eq!(
            scene_input.mechanicals[0].design_path.as_deref(),
            Some(sc_path.as_path())
        );
        assert_eq!(
            scene_input.display.mechanical_mode,
            MechanicalDisplayMode::XRay
        );

        // 3. Enter Measure mode, pick main board top face (z=1.6, +Z) and housing interior ceiling (z=20.0, -Z).
        state.toggle_measure_mode();
        assert!(state.measure_mode);
        let pick_board = MeasurePick {
            label: "main · top face".into(),
            body_id: "main".into(),
            is_mechanical: false,
            point_mm: [10.0, 10.0, 1.6],
            normal: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
            is_planar: true,
            port_ref: PortRef::face_frame(
                "main",
                false,
                TransformSpec::from_frame(
                    [10.0, 10.0, 1.6],
                    [0.0, 0.0, 1.0],
                    Some([1.0, 0.0, 0.0]),
                ),
                Some("main".into()),
                Some("top_face".into()),
            ),
            face_triangles: Vec::new(),
        };
        let pick_wall = MeasurePick {
            label: "housing · Shell · ceiling".into(),
            body_id: "housing".into(),
            is_mechanical: true,
            point_mm: [10.0, 10.0, 20.0],
            normal: [0.0, 0.0, -1.0],
            index_axis: [1.0, 0.0, 0.0],
            is_planar: true,
            port_ref: PortRef::face_frame(
                "housing",
                true,
                TransformSpec::from_frame(
                    [10.0, 10.0, 20.0],
                    [0.0, 0.0, -1.0],
                    Some([1.0, 0.0, 0.0]),
                ),
                Some("Shell".into()),
                Some("F1:end".into()),
            ),
            face_triangles: Vec::new(),
        };
        state.record_measure_pick(pick_board);
        state.record_measure_pick(pick_wall);
        let res = state.measure_result.as_ref().ok_or("measure result")?;
        assert!(
            (res.distance_mm - 18.4).abs() < 1e-4,
            "d={}",
            res.distance_mm
        );
        assert!((res.delta_mm[0]).abs() < 1e-4);
        assert!((res.delta_mm[1]).abs() < 1e-4);
        assert!((res.delta_mm[2] - 18.4).abs() < 1e-4);
        assert!(res.parallel_planes);

        // Verify MeasureDimension overlay & pill formatting.
        let overlay = state.build_overlay();
        let m_ov = overlay.measure.as_ref().ok_or("measure overlay")?;
        assert!(
            m_ov.label.contains("d = 18.40 mm") && m_ov.label.contains("ΔZ 18.40"),
            "unexpected pill label: {}",
            m_ov.label
        );

        // 4. Convert to Driving Mate (PlanarFlush, 5.0 mm clearance, move body A = "main" while housing stays grounded).
        let mate_id =
            state.convert_measurement_to_driving_mate(MateKind::PlanarFlush, 5.0, true)?;
        let loaded = state.loaded.as_ref().ok_or("loaded")?;
        assert!(loaded.spec.mates.iter().any(|m| m.id == mate_id));
        assert!(
            loaded.resolved.conflicts.is_empty(),
            "conflicts: {:?}",
            loaded.resolved.conflicts
        );
        assert!(
            loaded.resolved.solver_errors.is_empty(),
            "errors: {:?}",
            loaded.resolved.solver_errors
        );
        let main_rb = loaded.resolved.boards.get("main").ok_or("main board")?;
        let solved_top_z = main_rb.transform.apply([10.0, 10.0, 1.6])[2];
        assert!(
            (solved_top_z - 15.0).abs() < 1e-2,
            "expected main top face at z=15.0 mm (5.0 mm clearance from housing z=20.0), got {solved_top_z:.4}"
        );
        Ok(())
    }

    #[test]
    fn embedded_enclosure_collision_survives_undo_redo_and_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assembly::{
            AssemblyConnection, LinkedMechanicalRef, NetBridge, NetBridgePurpose, PortRef,
        };
        use sparksmith_core::model::container::{
            AssemblyManifestEntry, MechanicalManifestEntry, PreservedEntry,
        };
        use sparksmith_solidcraft::linked_design::LinkedDesign;

        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = Engine::demo()?;

        // Author a real SolidCraft enclosure that overlaps the grounded main PCB
        // substrate (`z = 0..1.6`) and store it ONLY as an in-container `.solidcraft`
        // entry (no external file path on disk).
        let dir = tempfile::tempdir()?;
        let sc_path = dir.path().join("housing.solidcraft");
        let mut sc = LinkedDesign::new("Housing")?;
        sc.solid_box("CollisionWall", [0.0, 0.0, -2.0], [30.0, 30.0, 6.0])?;
        let write_sc = |target: &str,
                        write: &mut dyn FnMut(&str) -> sparksmith_solidcraft::Result<()>|
         -> sparksmith_solidcraft::Result<()> { write(target) };
        let sc_str = sc_path.to_str().ok_or("non-utf8 sc path")?;
        sc.save(sparksmith_solidcraft::native::files::NewFile::new(
            sc_str, &write_sc,
        ))?;
        let sc_bytes = std::fs::read(&sc_path)?;
        drop(dir);

        let mut ws = crate::app::workspace::ProjectWorkspace::single_from_engine(&engine);
        let board_id = ws.active_board_id().to_owned();

        let mut spec = AssemblySpec::new(
            "EmbeddedEnclosureUndo",
            vec![BoardEntry {
                id: board_id.clone(),
                title: Some("Main PCB".into()),
                prefix: Some("B1".into()),
                board_id: Some(board_id.clone()),
                project_path: None,
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                substrate: BoardSubstrate::Rigid,
                thickness_override_nm: None,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        spec.linked_mechanicals
            .push(LinkedMechanicalRef::in_container("housing", "housing"));

        let asm_json = serde_json::to_vec_pretty(&spec)?;
        ws.assemblies.push(AssemblyManifestEntry {
            id: "main-asm".into(),
            name: "EmbeddedEnclosureUndo".into(),
            path: "assemblies/main-asm.json".into(),
        });
        ws.mechanical.push(MechanicalManifestEntry {
            id: "housing".into(),
            path: "mechanical/housing.solidcraft".into(),
        });
        ws.extra_entries.insert(
            "assemblies/main-asm.json".into(),
            PreservedEntry::Text(Arc::from(asm_json)),
        );
        ws.extra_entries.insert(
            "mechanical/housing.solidcraft".into(),
            PreservedEntry::Binary(Arc::from(sc_bytes)),
        );

        let mut state = AssemblyInspectorState::default();
        state.select_workspace_assembly("main-asm");
        state.sync_from_workspace(&ws, &engine, 1);

        let has_enclosure_collision = |st: &AssemblyInspectorState| -> bool {
            st.loaded
                .as_ref()
                .is_some_and(|l| l.report.has_code("assembly.enclosure_collision_3d"))
        };

        assert!(
            has_enclosure_collision(&state),
            "initial sync must detect embedded enclosure collision, findings: {:?}",
            state.loaded.as_ref().map(|l| &l.report.findings)
        );

        // 1. Move board far clear of the enclosure -> collision disappears.
        let clear_pose = TransformSpec::new(
            [
                Nm::from_mm_f64_rounded(200.0)?,
                Nm::from_mm_f64_rounded(200.0)?,
                Nm::ZERO,
            ],
            [Angle::ZERO; 3],
        );
        state.apply_board_pose(&board_id, true, clear_pose)?;
        assert!(
            !has_enclosure_collision(&state),
            "board moved clear of enclosure should not collide"
        );

        // 2. Undo must restore the colliding pose AND still detect the embedded enclosure collision!
        let undone = state.undo()?;
        assert!(undone.is_some(), "expected undo entry");
        assert!(
            has_enclosure_collision(&state),
            "undo dropped embedded enclosure collision from report! findings: {:?}",
            state.loaded.as_ref().map(|l| &l.report.findings)
        );

        // 3. Redo back to clear, then undo again to colliding.
        let redone = state.redo()?;
        assert!(redone.is_some(), "expected redo entry");
        assert!(!has_enclosure_collision(&state));
        state.undo()?;
        assert!(
            has_enclosure_collision(&state),
            "second undo must still detect embedded enclosure collision"
        );

        // 4. Net-bridge purpose update & removal (previously called `recompute_loaded`)
        //    must also keep detecting the embedded enclosure collision.
        let bridge_id = state.add_net_bridge(NetBridge {
            id: "br1".into(),
            connection_id: None,
            board_a: board_id.clone(),
            net_a: "GND".into(),
            board_b: board_id.clone(),
            net_b: "GND".into(),
            purpose: NetBridgePurpose::StarGround,
            note: None,
        })?;
        assert!(has_enclosure_collision(&state));
        state.set_net_bridge_purpose(&bridge_id, NetBridgePurpose::SignalAlias)?;
        assert!(
            has_enclosure_collision(&state),
            "set_net_bridge_purpose dropped embedded enclosure collision"
        );
        state.remove_net_bridge(&bridge_id)?;
        assert!(
            has_enclosure_collision(&state),
            "remove_net_bridge dropped embedded enclosure collision"
        );

        // 5. Connection removal (previously called `recompute_loaded`) must preserve it too.
        state.upsert_connection(
            None,
            AssemblyConnection::DirectMate {
                id: "ic1".into(),
                port_a: PortRef::component(&board_id, "J1", "mate"),
                port_b: PortRef::component(&board_id, "J2", "mate"),
                pin_map: sparksmith_assembly::PinMapMode::OneToOne,
                isolated: false,
            },
        )?;
        assert!(has_enclosure_collision(&state));
        state.remove_connection("ic1")?;
        assert!(
            has_enclosure_collision(&state),
            "remove_connection dropped embedded enclosure collision"
        );
        Ok(())
    }

    #[test]
    fn undo_of_remove_board_restores_board_mates_connections_and_solves_cleanly() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("controller.sparksmith");
        let p2 = dir.path().join("sensor.sparksmith");
        write_demo_board_with_gender(&p1, "Controller", 45.0, 35.0, PortGender::Male)?;
        write_demo_board_with_gender(&p2, "Sensor", 30.0, 25.0, PortGender::Female)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("undo-remove-board");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;

        let (conn1, conn2, orig_rev, orig_status) = {
            let loaded = state.loaded.as_ref().ok_or("loaded")?;
            let c1 = board_connector_designators(loaded.projects.get(&b1))
                .into_iter()
                .next()
                .ok_or("no conn1")?;
            let c2 = board_connector_designators(loaded.projects.get(&b2))
                .into_iter()
                .next()
                .ok_or("no conn2")?;
            (
                c1,
                c2,
                loaded.board_revisions.get(&b2).cloned(),
                loaded.board_statuses.get(&b2).cloned(),
            )
        };

        state.add_board_mate(
            &b2,
            AssemblyMate {
                id: "m_sensor".into(),
                port_a: PortRef::component(&b1, &conn1, "mate"),
                port_b: PortRef::component(&b2, &conn2, "mate"),
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::ZERO,
                offset_nm: Nm::new(10_000_000)?,
                suppressed: false,
            },
        )?;
        state.upsert_connection(
            None,
            AssemblyConnection::DirectMate {
                id: "b2b_sensor".into(),
                port_a: PortRef::component(&b1, &conn1, "mate"),
                port_b: PortRef::component(&b2, &conn2, "mate"),
                pin_map: PinMapMode::AutoFromGeometry,
                isolated: false,
            },
        )?;

        // Removing b2 prunes b2 and all mates/connections touching it.
        state.remove_board(&b2)?;
        {
            let loaded = state.loaded.as_ref().ok_or("loaded after remove")?;
            assert_eq!(loaded.spec.boards.len(), 1);
            assert!(!loaded.projects.contains_key(&b2));
            assert!(loaded.spec.mates.is_empty());
            assert!(loaded.spec.connections.is_empty());
            assert!(loaded.solve_error.is_none());
        }

        // Undo MUST restore b2's project, drafts, revision, status, mate, connection, and solve cleanly!
        let undone = state.undo()?;
        assert!(undone.is_some());
        {
            let loaded = state.loaded.as_ref().ok_or("loaded after undo")?;
            assert_eq!(loaded.spec.boards.len(), 2);
            assert!(loaded.projects.contains_key(&b2));
            assert!(loaded.drafts.contains_key(&b2));
            assert_eq!(loaded.board_revisions.get(&b2).cloned(), orig_rev);
            assert_eq!(loaded.board_statuses.get(&b2).cloned(), orig_status);
            assert_eq!(loaded.spec.mates.len(), 1);
            assert_eq!(loaded.spec.connections.len(), 1);
            assert_eq!(loaded.resolved.boards.len(), 2);
            assert!(loaded.solve_error.is_none());
            loaded.check_release_ready()?;
        }

        // Redo re-removes b2 cleanly, and a second undo restores it again!
        assert!(state.redo()?.is_some());
        assert_eq!(state.loaded.as_ref().map(|l| l.spec.boards.len()), Some(1));
        assert!(state.undo()?.is_some());
        assert_eq!(state.loaded.as_ref().map(|l| l.spec.boards.len()), Some(2));
        assert!(
            state
                .loaded
                .as_ref()
                .is_some_and(|l| l.projects.contains_key(&b2) && l.resolved.boards.len() == 2)
        );
        Ok(())
    }

    #[test]
    fn failed_undo_preserves_undo_stack_and_current_assembly_state() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        write_demo_board_with_gender(&p1, "Main", 40.0, 30.0, PortGender::Male)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("tx-undo");
        let b1 = state.add_board_from_path(p1)?;
        let before_spec = state.loaded.as_ref().ok_or("loaded")?.spec.clone();

        // Push a deliberately invalid undo snapshot referencing a missing board.
        let mut broken_spec = before_spec.clone();
        broken_spec.boards.push(BoardEntry {
            id: "ghost".into(),
            title: None,
            prefix: None,
            board_id: Some("ghost".into()),
            project_path: None,
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        });
        state.undo_stack.push(AssemblyUndoEntry {
            label: "broken snapshot".into(),
            spec: broken_spec,
            restored_boards: BTreeMap::new(),
        });
        let stack_len_before = state.undo_stack.len();

        let err = state.undo();
        assert!(err.is_err(), "undo of unsolvable snapshot must fail");
        assert_eq!(
            state.undo_stack.len(),
            stack_len_before,
            "failed undo must NOT pop undo_stack"
        );
        assert!(state.can_undo());
        assert!(!state.can_redo());
        let loaded = state.loaded.as_ref().ok_or("loaded after failed undo")?;
        assert_eq!(loaded.spec, before_spec);
        assert!(loaded.projects.contains_key(&b1));
        assert!(
            loaded.solve_error.is_none(),
            "failed undo must leave the current valid assembly solve_error untouched"
        );
        Ok(())
    }

    #[test]
    fn add_port_mate_rejects_incompatible_ports_without_polluting_undo_stack() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("m1.sparksmith");
        let p2 = dir.path().join("m2.sparksmith");
        // Same gender (Male + Male) -> incompatible mechanical mate.
        write_demo_board_with_gender(&p1, "M1", 40.0, 30.0, PortGender::Male)?;
        write_demo_board_with_gender(&p2, "M2", 40.0, 30.0, PortGender::Male)?;

        let mut state = AssemblyInspectorState::default();
        state.new_assembly("compat-ui");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;
        let (c1, c2) = {
            let loaded = state.loaded.as_ref().ok_or("loaded")?;
            (
                board_connector_designators(loaded.projects.get(&b1))
                    .into_iter()
                    .next()
                    .ok_or("c1")?,
                board_connector_designators(loaded.projects.get(&b2))
                    .into_iter()
                    .next()
                    .ok_or("c2")?,
            )
        };
        let undo_before = state.undo_stack.len();
        let res = state.add_port_mate(
            PortRef::component(&b1, &c1, "mate"),
            PortRef::component(&b2, &c2, "mate"),
            MateKind::Rigid,
        );
        assert!(res.is_err());
        assert!(
            res.err()
                .unwrap_or_default()
                .contains("incompatible mate ports")
        );
        assert_eq!(state.undo_stack.len(), undo_before);
        assert!(
            state
                .loaded
                .as_ref()
                .is_some_and(|l| l.spec.mates.is_empty())
        );
        Ok(())
    }
}
