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
use sparksmith_assembly::{
    AssemblyCheckReport, AssemblyMaterialKind, AssemblyMeshPart, AssemblySpec, BoardEntry,
    BoardPlacement, BoardSubstrate, BoardToBoardLink, ConductorKind, ContactSide, FfcCableType,
    FfcPinOrder, FfcRibbonLink, FindingSeverity, FoldAxis, HarnessWire, Interconnect,
    MateConstraint, PinMapMode, ResolvedAssembly, ResolvedFfc, ResolvedHarness,
    ResolvedInterconnect, UnifiedAssemblyBom, WireHarnessLink, bom, build_unified_bom,
    check_assembly, collect_assembly_mesh_parts,
};
use sparksmith_core::fabrication::mixed_panel::MixedPanelSuggestRequest;
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{FabricationOptions, Outputs};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Project;
use sparksmith_core::units::{Angle, Nm, SignedAngle};
use sparksmith_io::fabrication::{
    MixedPanelBoard, MixedPanelExportRequest, MixedPanelPlan, export_mixed_panel_staged,
    mixed_panel_input_fingerprint, plan_mixed_panel,
};
use sparksmith_solidcraft::export::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, WireHarnessScSpec,
    export_assembly_glb, export_wire_harness_sc,
};
use sparksmith_solidcraft::native::files::NewFile;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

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

/// Mate constraint type selector in the inline Board Mate Editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MateKindChoice {
    #[default]
    Explicit,
    StackedBoardToBoard,
    RightAngle,
    MountingBossOffset,
}

/// Inline editable state for editing one board's 3D placement / mate constraint.
#[derive(Clone, Debug)]
pub struct MateEditorDraft {
    pub board_id: String,
    pub kind: MateKindChoice,
    pub origin_mm: [String; 3],
    pub rot_deg: [String; 3],
    pub parent_board: String,
    pub parent_connector: String,
    pub child_connector: String,
    pub mated_height_mm: String,
    pub mate_rotation_deg: String,
    pub face_to_face: bool,
    pub right_angle_offset_mm: [String; 3],
    pub fold_axis: FoldAxis,
    pub angle_deg: String,
    pub parent_datum_mm: [String; 3],
    pub child_datum_mm: [String; 3],
    pub standoff_height_mm: String,
}

impl MateEditorDraft {
    fn from_entry(entry: &BoardEntry, other_boards: &[String]) -> Self {
        let default_parent = other_boards.first().cloned().unwrap_or_default();
        let mut draft = Self {
            board_id: entry.id.clone(),
            kind: MateKindChoice::Explicit,
            origin_mm: ["0.0".into(), "0.0".into(), "0.0".into()],
            rot_deg: ["0.0".into(), "0.0".into(), "0.0".into()],
            parent_board: default_parent,
            parent_connector: "J1".into(),
            child_connector: "J1".into(),
            mated_height_mm: "8.5".into(),
            mate_rotation_deg: "0.0".into(),
            face_to_face: true,
            right_angle_offset_mm: ["0.0".into(), "0.0".into(), "0.0".into()],
            fold_axis: FoldAxis::X,
            angle_deg: "90.0".into(),
            parent_datum_mm: ["5.0".into(), "5.0".into(), "0.0".into()],
            child_datum_mm: ["5.0".into(), "5.0".into(), "0.0".into()],
            standoff_height_mm: "10.0".into(),
        };
        match &entry.placement {
            BoardPlacement::Explicit {
                origin_nm,
                rotation_mdeg,
            } => {
                draft.kind = MateKindChoice::Explicit;
                draft.origin_mm = [
                    format!("{:.3}", origin_nm[0].to_mm_f64()),
                    format!("{:.3}", origin_nm[1].to_mm_f64()),
                    format!("{:.3}", origin_nm[2].to_mm_f64()),
                ];
                draft.rot_deg = [
                    format!("{:.2}", rotation_mdeg[0].to_degrees_f64()),
                    format!("{:.2}", rotation_mdeg[1].to_degrees_f64()),
                    format!("{:.2}", rotation_mdeg[2].to_degrees_f64()),
                ];
            }
            BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                parent_board,
                parent_connector,
                child_connector,
                mated_height_nm,
                rotation_mdeg,
                face_to_face,
            }) => {
                draft.kind = MateKindChoice::StackedBoardToBoard;
                draft.parent_board = parent_board.clone();
                draft.parent_connector = parent_connector.clone();
                draft.child_connector = child_connector.clone();
                draft.mated_height_mm = format!("{:.3}", mated_height_nm.to_mm_f64());
                draft.mate_rotation_deg = format!("{:.2}", rotation_mdeg.to_degrees_f64());
                draft.face_to_face = *face_to_face;
            }
            BoardPlacement::Mate(MateConstraint::RightAngle {
                parent_board,
                parent_connector,
                child_connector,
                offset_nm,
                fold_axis,
                angle_mdeg,
            }) => {
                draft.kind = MateKindChoice::RightAngle;
                draft.parent_board = parent_board.clone();
                draft.parent_connector = parent_connector.clone();
                draft.child_connector = child_connector.clone();
                draft.right_angle_offset_mm = [
                    format!("{:.3}", offset_nm[0].to_mm_f64()),
                    format!("{:.3}", offset_nm[1].to_mm_f64()),
                    format!("{:.3}", offset_nm[2].to_mm_f64()),
                ];
                draft.fold_axis = *fold_axis;
                draft.angle_deg = format!("{:.2}", angle_mdeg.to_degrees_f64());
            }
            BoardPlacement::Mate(MateConstraint::MountingBossOffset {
                parent_board,
                parent_datum_nm,
                child_datum_nm,
                standoff_height_nm,
                rotation_mdeg,
            }) => {
                draft.kind = MateKindChoice::MountingBossOffset;
                draft.parent_board = parent_board.clone();
                draft.parent_datum_mm = [
                    format!("{:.3}", parent_datum_nm[0].to_mm_f64()),
                    format!("{:.3}", parent_datum_nm[1].to_mm_f64()),
                    format!("{:.3}", parent_datum_nm[2].to_mm_f64()),
                ];
                draft.child_datum_mm = [
                    format!("{:.3}", child_datum_nm[0].to_mm_f64()),
                    format!("{:.3}", child_datum_nm[1].to_mm_f64()),
                    format!("{:.3}", child_datum_nm[2].to_mm_f64()),
                ];
                draft.standoff_height_mm = format!("{:.3}", standoff_height_nm.to_mm_f64());
                draft.mate_rotation_deg = format!("{:.2}", rotation_mdeg.to_degrees_f64());
            }
        }
        draft
    }

    fn build_placement(&self) -> Result<BoardPlacement, String> {
        match self.kind {
            MateKindChoice::Explicit => {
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
                Ok(BoardPlacement::Explicit {
                    origin_nm,
                    rotation_mdeg,
                })
            }
            MateKindChoice::StackedBoardToBoard => {
                if self.parent_board.trim().is_empty() {
                    return Err("Select a parent board for the stacked mate".into());
                }
                let mated_height_nm = parse_pos_nm_mm(&self.mated_height_mm, "Mated height")?;
                let rotation_mdeg = parse_angle_deg(&self.mate_rotation_deg, "Rotation")?;
                Ok(BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                    parent_board: self.parent_board.trim().to_owned(),
                    parent_connector: self.parent_connector.trim().to_owned(),
                    child_connector: self.child_connector.trim().to_owned(),
                    mated_height_nm,
                    rotation_mdeg,
                    face_to_face: self.face_to_face,
                }))
            }
            MateKindChoice::RightAngle => {
                if self.parent_board.trim().is_empty() {
                    return Err("Select a parent board for the right-angle mate".into());
                }
                let offset_nm = [
                    parse_nm_mm(&self.right_angle_offset_mm[0], "Offset X")?,
                    parse_nm_mm(&self.right_angle_offset_mm[1], "Offset Y")?,
                    parse_nm_mm(&self.right_angle_offset_mm[2], "Offset Z")?,
                ];
                let angle_mdeg = parse_signed_angle_deg(&self.angle_deg, "Fold angle")?;
                Ok(BoardPlacement::Mate(MateConstraint::RightAngle {
                    parent_board: self.parent_board.trim().to_owned(),
                    parent_connector: self.parent_connector.trim().to_owned(),
                    child_connector: self.child_connector.trim().to_owned(),
                    offset_nm,
                    fold_axis: self.fold_axis,
                    angle_mdeg,
                }))
            }
            MateKindChoice::MountingBossOffset => {
                if self.parent_board.trim().is_empty() {
                    return Err("Select a parent board for the mounting standoff mate".into());
                }
                let parent_datum_nm = [
                    parse_nm_mm(&self.parent_datum_mm[0], "Parent datum X")?,
                    parse_nm_mm(&self.parent_datum_mm[1], "Parent datum Y")?,
                    parse_nm_mm(&self.parent_datum_mm[2], "Parent datum Z")?,
                ];
                let child_datum_nm = [
                    parse_nm_mm(&self.child_datum_mm[0], "Child datum X")?,
                    parse_nm_mm(&self.child_datum_mm[1], "Child datum Y")?,
                    parse_nm_mm(&self.child_datum_mm[2], "Child datum Z")?,
                ];
                let standoff_height_nm =
                    parse_pos_nm_mm(&self.standoff_height_mm, "Standoff height")?;
                let rotation_mdeg = parse_angle_deg(&self.mate_rotation_deg, "Rotation")?;
                Ok(BoardPlacement::Mate(MateConstraint::MountingBossOffset {
                    parent_board: self.parent_board.trim().to_owned(),
                    parent_datum_nm,
                    child_datum_nm,
                    standoff_height_nm,
                    rotation_mdeg,
                }))
            }
        }
    }
}

/// Kind selector in the Add / Edit Interconnect form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterconnectKindChoice {
    #[default]
    WireHarness,
    FfcRibbon,
    BoardToBoard,
}

/// Pin-mapping selector for Board-to-Board interconnects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum B2bPinMapChoice {
    #[default]
    OneToOne,
    Reversed,
}

/// Editable single wire row inside the Wire Harness authoring form.
#[derive(Clone, Debug)]
pub struct WireRowDraft {
    pub wire_id: String,
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    pub awg: String,
    pub color: String,
}

/// Editable Add / Edit Interconnect draft form.
#[derive(Clone, Debug)]
pub struct InterconnectEditorDraft {
    /// Original ID if editing an existing interconnect; `None` when adding new.
    pub editing_id: Option<String>,
    pub kind: InterconnectKindChoice,
    pub id: String,
    pub isolated: bool,
    // Shared board/connector A & B fields (used for FFC, B2B, and Harness 1:1 auto-fill)
    pub board_a: String,
    pub connector_a: String,
    pub board_b: String,
    pub connector_b: String,
    // Board-to-Board fields
    pub b2b_pin_map: B2bPinMapChoice,
    // FFC/FPC Ribbon fields
    pub contact_side_a: ContactSide,
    pub contact_side_b: ContactSide,
    pub cable_type: FfcCableType,
    pub pin_count: String,
    pub pitch_mm: String,
    pub nominal_length_mm: String,
    pub min_bend_radius_mm: String,
    pub expect_pin1_to_pin1: bool,
    // Wire Harness (JST jumper cable) fields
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
        let next_idx = loaded.spec.interconnects.len() + 1;
        let id = match kind {
            InterconnectKindChoice::WireHarness => format!("harness-{next_idx}"),
            InterconnectKindChoice::FfcRibbon => format!("ffc-{next_idx}"),
            InterconnectKindChoice::BoardToBoard => format!("b2b-{next_idx}"),
        };
        let default_wire = WireRowDraft {
            wire_id: "W1".into(),
            from_board: b1.clone(),
            from_connector: c1.clone(),
            from_pin: "1".into(),
            to_board: b2.clone(),
            to_connector: c2.clone(),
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
            board_b: b2,
            connector_b: c2,
            b2b_pin_map: B2bPinMapChoice::OneToOne,
            contact_side_a: ContactSide::BottomContact,
            contact_side_b: ContactSide::BottomContact,
            cable_type: FfcCableType::SameSideTypeA,
            pin_count: "10".into(),
            pitch_mm: "0.50".into(),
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

    fn from_interconnect(ic: &Interconnect, loaded: &LoadedAssembly) -> Self {
        let mut draft = match ic {
            Interconnect::WireHarness(_) => {
                Self::new_default(loaded, InterconnectKindChoice::WireHarness)
            }
            Interconnect::FfcRibbon(_) => {
                Self::new_default(loaded, InterconnectKindChoice::FfcRibbon)
            }
            Interconnect::BoardToBoard(_) => {
                Self::new_default(loaded, InterconnectKindChoice::BoardToBoard)
            }
        };
        draft.editing_id = Some(ic.id().to_owned());
        draft.id = ic.id().to_owned();
        match ic {
            Interconnect::BoardToBoard(l) => {
                draft.kind = InterconnectKindChoice::BoardToBoard;
                draft.board_a = l.board_a.clone();
                draft.connector_a = l.connector_a.clone();
                draft.board_b = l.board_b.clone();
                draft.connector_b = l.connector_b.clone();
                draft.b2b_pin_map = match l.pin_map {
                    PinMapMode::Reversed => B2bPinMapChoice::Reversed,
                    PinMapMode::OneToOne | PinMapMode::Explicit(_) => B2bPinMapChoice::OneToOne,
                };
                draft.isolated = l.isolated;
            }
            Interconnect::FfcRibbon(l) => {
                draft.kind = InterconnectKindChoice::FfcRibbon;
                draft.board_a = l.board_a.clone();
                draft.connector_a = l.connector_a.clone();
                draft.contact_side_a = l.contact_side_a;
                draft.board_b = l.board_b.clone();
                draft.connector_b = l.connector_b.clone();
                draft.contact_side_b = l.contact_side_b;
                draft.cable_type = l.cable_type;
                draft.pin_count = l.pin_count.to_string();
                draft.pitch_mm = format!("{:.3}", l.pitch_nm.to_mm_f64());
                draft.nominal_length_mm = l
                    .nominal_length_nm
                    .map(|n| format!("{:.1}", n.to_mm_f64()))
                    .unwrap_or_default();
                draft.min_bend_radius_mm = format!("{:.2}", l.min_bend_radius_nm.to_mm_f64());
                draft.expect_pin1_to_pin1 = l.expect_pin1_to_pin1;
                draft.isolated = l.isolated;
            }
            Interconnect::WireHarness(l) => {
                draft.kind = InterconnectKindChoice::WireHarness;
                draft.harness_name = l.name.clone();
                draft.harness_sleeve = l.sleeve.clone().unwrap_or_default();
                draft.harness_termination_mm =
                    format!("{:.1}", l.extra_termination_length_nm.to_mm_f64());
                draft.isolated = l.isolated;
                if let Some(first) = l.wires.first() {
                    draft.board_a = first.from_board.clone();
                    draft.connector_a = first.from_connector.clone();
                    draft.board_b = first.to_board.clone();
                    draft.connector_b = first.to_connector.clone();
                    draft.harness_default_awg = first.awg.to_string();
                }
                draft.wires = l
                    .wires
                    .iter()
                    .map(|w| WireRowDraft {
                        wire_id: w.wire_id.clone(),
                        from_board: w.from_board.clone(),
                        from_connector: w.from_connector.clone(),
                        from_pin: w.from_pin.clone(),
                        to_board: w.to_board.clone(),
                        to_connector: w.to_connector.clone(),
                        to_pin: w.to_pin.clone(),
                        awg: w.awg.to_string(),
                        color: w.color.clone(),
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
                from_pin,
                to_board: self.board_b.clone(),
                to_connector: self.connector_b.clone(),
                to_pin,
                awg: awg.clone(),
                color,
            });
        }
        self.wires = wires;
    }

    fn build_ffc_link(&self) -> Result<FfcRibbonLink, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Interconnect ID cannot be empty".into());
        }
        let pin_count: u32 = self
            .pin_count
            .trim()
            .parse()
            .map_err(|_| "Pin count must be a positive integer (1–256)".to_owned())?;
        let pitch_nm = parse_pos_nm_mm(&self.pitch_mm, "Pitch")?;
        let min_bend_radius_nm = parse_pos_nm_mm(&self.min_bend_radius_mm, "Min bend radius")?;
        let nominal_length_nm = if self.nominal_length_mm.trim().is_empty() {
            None
        } else {
            Some(parse_pos_nm_mm(&self.nominal_length_mm, "Nominal length")?)
        };
        Ok(FfcRibbonLink {
            id: id.to_owned(),
            board_a: self.board_a.trim().to_owned(),
            connector_a: self.connector_a.trim().to_owned(),
            contact_side_a: self.contact_side_a,
            board_b: self.board_b.trim().to_owned(),
            connector_b: self.connector_b.trim().to_owned(),
            contact_side_b: self.contact_side_b,
            cable_type: self.cable_type,
            pin_count,
            pitch_nm,
            thickness_nm: Nm::try_new(300_000).unwrap_or(Nm::ZERO),
            min_bend_radius_nm,
            nominal_length_nm,
            slack_nm: Nm::try_new(8_000_000).unwrap_or(Nm::ZERO),
            part_number: None,
            expect_pin1_to_pin1: self.expect_pin1_to_pin1,
            isolated: self.isolated,
        })
    }

    fn build_interconnect(&self) -> Result<Interconnect, String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("Interconnect ID cannot be empty".into());
        }
        match self.kind {
            InterconnectKindChoice::BoardToBoard => {
                Ok(Interconnect::BoardToBoard(BoardToBoardLink {
                    id: id.to_owned(),
                    board_a: self.board_a.trim().to_owned(),
                    connector_a: self.connector_a.trim().to_owned(),
                    board_b: self.board_b.trim().to_owned(),
                    connector_b: self.connector_b.trim().to_owned(),
                    pin_map: match self.b2b_pin_map {
                        B2bPinMapChoice::OneToOne => PinMapMode::OneToOne,
                        B2bPinMapChoice::Reversed => PinMapMode::Reversed,
                    },
                    isolated: self.isolated,
                }))
            }
            InterconnectKindChoice::FfcRibbon => {
                Ok(Interconnect::FfcRibbon(self.build_ffc_link()?))
            }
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
                        from_board: w.from_board.trim().to_owned(),
                        from_connector: w.from_connector.trim().to_owned(),
                        from_pin: w.from_pin.trim().to_owned(),
                        to_board: w.to_board.trim().to_owned(),
                        to_connector: w.to_connector.trim().to_owned(),
                        to_pin: w.to_pin.trim().to_owned(),
                        awg,
                        color: w.color.trim().to_owned(),
                        signal_hint: None,
                        waypoints_override_nm: None,
                        conductor_kind: ConductorKind::DiscreteWire,
                    });
                }
                Ok(Interconnect::WireHarness(WireHarnessLink {
                    id: id.to_owned(),
                    name,
                    wires,
                    route_waypoints_nm: Vec::new(),
                    extra_termination_length_nm,
                    sleeve,
                    isolated: self.isolated,
                }))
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
    pub resolved: ResolvedAssembly,
    pub report: AssemblyCheckReport,
    pub unified_bom: UnifiedAssemblyBom,
}

/// Persistent UI state for the Multi-Board Assembly Authoring & Inspector window.
pub struct AssemblyInspectorState {
    pub open: bool,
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
    picking_file: Option<Receiver<Option<PathBuf>>>,
    picking_save_as: Option<Receiver<Option<PathBuf>>>,
    picking_add_board: Option<Receiver<Option<PathBuf>>>,
    picking_export_dir: Option<Receiver<Option<PathBuf>>>,
}

impl Default for AssemblyInspectorState {
    fn default() -> Self {
        Self {
            open: false,
            tab: AssemblyTab::BoardsMates,
            path_input: String::new(),
            add_board_path_input: String::new(),
            export_dir_input: String::new(),
            panel_prefer: AssemblyPanelPrefer::Auto,
            panel_include_odb: true,
            loaded: None,
            panel_plan: None,
            mate_editor: None,
            ic_editor: None,
            status_note: None,
            error: None,
            written_files: Vec::new(),
            picking_file: None,
            picking_save_as: None,
            picking_add_board: None,
            picking_export_dir: None,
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
            resolved: empty_resolved_assembly(),
            report: empty_check_report(),
            unified_bom: empty_unified_bom(),
        });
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

    /// Add an external `.sparksmith` board to the loaded assembly and live re-solve.
    pub fn add_board_from_path(&mut self, board_path: PathBuf) -> Result<String, String> {
        if self.loaded.is_none() {
            self.new_assembly("new-assembly");
        }
        let editor_file = sparksmith_io::persistence::read_project(&board_path)
            .map_err(|e| format!("Could not open '{}': {e}", board_path.display()))?;
        let Some(loaded) = self.loaded.as_mut() else {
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

        loaded.spec.boards.push(BoardEntry {
            id: id.clone(),
            title,
            prefix: Some(prefix),
            board_id: None,
            project_path: Some(stored_path),
            placement: BoardPlacement::Explicit {
                origin_nm: [origin_x_nm, Nm::ZERO, Nm::ZERO],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        });
        loaded.projects.insert(id.clone(), editor_file.project);
        loaded.drafts.insert(id.clone(), editor_file.drafts);
        loaded.dirty = true;
        recompute_loaded(loaded)?;
        self.panel_plan = None;
        self.error = None;
        self.status_note = Some(format!("Added board '{id}'"));
        Ok(id)
    }

    /// Remove a board by ID (pruning dangling mates/interconnects) and live re-solve.
    pub fn remove_board(&mut self, board_id: &str) -> Result<(), String> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        loaded.spec.boards.retain(|b| b.id != board_id);
        loaded.projects.remove(board_id);
        loaded.drafts.remove(board_id);
        // Reset any child board mated to the removed board back to Explicit origin.
        for b in &mut loaded.spec.boards {
            if let BoardPlacement::Mate(m) = &b.placement
                && m.parent_board() == board_id
            {
                b.placement = BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                };
            }
        }
        // Remove interconnects referencing the removed board.
        loaded.spec.interconnects.retain(|ic| match ic {
            Interconnect::BoardToBoard(l) => l.board_a != board_id && l.board_b != board_id,
            Interconnect::FfcRibbon(l) => l.board_a != board_id && l.board_b != board_id,
            Interconnect::WireHarness(l) => !l
                .wires
                .iter()
                .any(|w| w.from_board == board_id || w.to_board == board_id),
        });
        loaded.dirty = true;
        if self
            .mate_editor
            .as_ref()
            .is_some_and(|m| m.board_id == board_id)
        {
            self.mate_editor = None;
        }
        recompute_loaded(loaded)?;
        self.panel_plan = None;
        self.error = None;
        self.status_note = Some(format!("Removed board '{board_id}'"));
        Ok(())
    }

    /// Apply a new [`BoardPlacement`] to `board_id`, validating and live re-solving.
    pub fn apply_board_placement(
        &mut self,
        board_id: &str,
        placement: BoardPlacement,
    ) -> Result<(), String> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        let mut candidate = loaded.spec.clone();
        let entry = candidate
            .boards
            .iter_mut()
            .find(|b| b.id == board_id)
            .ok_or_else(|| format!("Board '{board_id}' not found"))?;
        entry.placement = placement;
        candidate.validate()?;
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let resolved = ResolvedAssembly::solve(&candidate, &refs)?;
        let report = check_assembly(&candidate, &refs)?;
        let unified_bom = build_unified_bom(&candidate, &refs)?;
        loaded.spec = candidate;
        loaded.resolved = resolved;
        loaded.report = report;
        loaded.unified_bom = unified_bom;
        loaded.dirty = true;
        self.panel_plan = None;
        self.error = None;
        self.status_note = Some(format!("Updated mate for '{board_id}'"));
        Ok(())
    }

    /// Add or update an [`Interconnect`] in the loaded assembly and live re-solve.
    pub fn upsert_interconnect(
        &mut self,
        editing_id: Option<&str>,
        interconnect: Interconnect,
    ) -> Result<(), String> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        let mut candidate = loaded.spec.clone();
        let ic_id = interconnect.id().to_owned();
        if let Some(orig) = editing_id {
            if let Some(slot) = candidate
                .interconnects
                .iter_mut()
                .find(|ic| ic.id() == orig)
            {
                *slot = interconnect;
            } else {
                candidate.interconnects.push(interconnect);
            }
        } else {
            candidate.interconnects.push(interconnect);
        }
        candidate.validate()?;
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let resolved = ResolvedAssembly::solve(&candidate, &refs)?;
        let report = check_assembly(&candidate, &refs)?;
        let unified_bom = build_unified_bom(&candidate, &refs)?;
        loaded.spec = candidate;
        loaded.resolved = resolved;
        loaded.report = report;
        loaded.unified_bom = unified_bom;
        loaded.dirty = true;
        self.error = None;
        self.status_note = Some(format!("Saved interconnect '{ic_id}'"));
        Ok(())
    }

    /// Delete an interconnect by ID and live re-solve.
    pub fn remove_interconnect(&mut self, id: &str) -> Result<(), String> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err("No active assembly".into());
        };
        loaded.spec.interconnects.retain(|ic| ic.id() != id);
        loaded.dirty = true;
        recompute_loaded(loaded)?;
        self.error = None;
        self.status_note = Some(format!("Removed interconnect '{id}'"));
        Ok(())
    }

    /// Export unified BOM (`unified-bom.csv`) and wire harness cut-list
    /// (`harness-cut-list.csv`) into `out_dir`.
    pub fn export_unified_bom(&mut self, out_dir: &Path) -> Result<Vec<String>, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open or create an assembly first".into());
        };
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
        let Some(plan) = &self.panel_plan else {
            return Err("Run Preview Mixed Panel first".into());
        };
        let (boards, _req) = build_assembly_panel_inputs(loaded, self.panel_prefer)?;
        let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
        let opts = FabricationOptions {
            base_name: Some(stem.clone()),
            outputs: Outputs {
                odb: self.panel_include_odb,
                ..Outputs::default()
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
        if loaded.spec.boards.is_empty() {
            return Err("Add at least one board before exporting .glb".into());
        }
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
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Open Multi-Board Assembly (.sparksmith-asm.json)")
            .add_filter("Sparksmith Assembly", &["json"]);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-open".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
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
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Save Multi-Board Assembly (.sparksmith-asm.json)")
            .set_file_name(default_name)
            .add_filter("Sparksmith Assembly", &["json"]);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-save".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked = pollster::block_on(dialog.save_file()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.picking_save_as = Some(rx);
        }
    }

    fn start_pick_add_board(&mut self, ctx: &egui::Context) {
        if self.picking_add_board.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Add .sparksmith board to assembly")
            .add_filter("Sparksmith Project", &["sparksmith"]);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-add-board".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.picking_add_board = Some(rx);
        }
    }

    fn start_pick_export_dir(&mut self, ctx: &egui::Context) {
        if self.picking_export_dir.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new().set_title("Choose assembly output folder");
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-outdir".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked =
                    pollster::block_on(dialog.pick_folder()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.picking_export_dir = Some(rx);
        }
    }
}

fn empty_resolved_assembly() -> ResolvedAssembly {
    ResolvedAssembly {
        boards: BTreeMap::new(),
        mechanicals: BTreeMap::new(),
        solve_order: Vec::new(),
    }
}

fn empty_check_report() -> AssemblyCheckReport {
    AssemblyCheckReport {
        assembly_name: String::new(),
        board_count: 0,
        interconnect_count: 0,
        findings: Vec::new(),
        cross_board_nets: Vec::new(),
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

fn recompute_loaded(loaded: &mut LoadedAssembly) -> Result<(), String> {
    if loaded.spec.boards.is_empty() {
        loaded.resolved = empty_resolved_assembly();
        loaded.report = empty_check_report();
        loaded.unified_bom = empty_unified_bom();
        return Ok(());
    }
    loaded.spec.validate()?;
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    loaded.resolved = ResolvedAssembly::solve(&loaded.spec, &refs)?;
    loaded.report = check_assembly(&loaded.spec, &refs)?;
    loaded.unified_bom = build_unified_bom(&loaded.spec, &refs)?;
    Ok(())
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

    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let resolved = ResolvedAssembly::solve(&spec, &refs)?;
    let report = check_assembly(&spec, &refs)?;
    let unified_bom = build_unified_bom(&spec, &refs)?;

    Ok(LoadedAssembly {
        path: Some(asm_path.to_path_buf()),
        dirty: false,
        spec,
        projects,
        drafts,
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

fn build_assembly_glb_scene<'a>(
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
    for ic in &loaded.spec.interconnects {
        let Interconnect::WireHarness(link) = ic else {
            continue;
        };
        let resolved = ResolvedHarness::resolve(link, &loaded.resolved, &refs)?;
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

/// Discover mounting hole / boss datum coordinates (in mm) on `project`.
fn board_mounting_holes_mm(project: Option<&Project>) -> Vec<(String, [f64; 3])> {
    let Some(project) = project else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pl in &project.placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let upper = inst.designator.to_ascii_uppercase();
        if upper.starts_with('H') || upper.starts_with("MH") || upper.starts_with("MT") {
            let pos = pl.position_mm();
            out.push((
                format!("{} ({:.1}, {:.1}) mm", inst.designator, pos[0], pos[1]),
                [pos[0], pos[1], 0.0],
            ));
        }
    }
    out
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

fn parse_signed_angle_deg(raw: &str, label: &str) -> Result<SignedAngle, String> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a finite angle in degrees"))?;
    if !v.is_finite() {
        return Err(format!("{label} must be finite"));
    }
    SignedAngle::from_degrees_f64_rounded(v).map_err(|e| format!("{label}: {e}"))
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
        let has_loaded = state.loaded.is_some();
        let can_save = state
            .loaded
            .as_ref()
            .is_some_and(|l| !l.spec.boards.is_empty());
        let open_style = if has_loaded {
            Button::Normal
        } else {
            Button::Primary
        };
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "New assembly", Button::Normal).clicked() {
                state.new_assembly("new-assembly");
            }
            if ui_kit::button(ui, "Open assembly…", open_style).clicked() {
                state.start_pick_manifest(ctx);
            }
            if ui_kit::button(ui, "Load path", Button::Normal).clicked() {
                let p = state.path_input.trim().to_owned();
                if p.is_empty() {
                    state.error = Some("Enter a .sparksmith-asm.json file path".into());
                } else if let Err(e) = state.load_manifest(PathBuf::from(p)) {
                    state.error = Some(e);
                }
            }
            ui.add_enabled_ui(can_save, |ui| {
                if ui_kit::button(ui, "Save", Button::Normal).clicked() {
                    let has_path = state.loaded.as_ref().and_then(|l| l.path.as_ref()).is_some();
                    if has_path {
                        if let Err(e) = state.save_manifest(None) {
                            state.error = Some(e);
                        }
                    } else {
                        state.start_pick_save_as(ctx);
                    }
                }
                if ui_kit::button(ui, "Save As…", Button::Normal).clicked() {
                    state.start_pick_save_as(ctx);
                }
            });
            if let Some(current_path) = state.loaded.as_ref().and_then(|l| l.path.clone())
                && ui_kit::button(ui, "Refresh", Button::Normal).clicked()
                && let Err(e) = state.load_manifest(current_path)
            {
                state.error = Some(e);
            }
        });

        let Some(loaded_summary) = state.loaded.as_ref().map(|l| {
            (
                l.spec.boards.len(),
                l.spec.interconnects.len(),
                l.report.errors().count(),
                l.report.warnings().count(),
                l.report.passed(),
                l.dirty,
            )
        }) else {
            kit::note(
                ui,
                "Create a new assembly or open a .sparksmith-asm.json manifest to author 3D board mates, FFC/FPC ribbons, wire harnesses, cross-board ERC & 3D clearance checks, unified BOM, mixed-board panels, and .glb/.sc exports.",
            );
            return;
        };

        if let Some(loaded) = state.loaded.as_mut() {
            let mut name = loaded.spec.name.clone();
            if kit::text_row(ui, "Assembly name", &mut name).changed() && name != loaded.spec.name {
                loaded.spec.name = name;
                loaded.dirty = true;
            }
            let mut desc = loaded.spec.description.clone().unwrap_or_default();
            if kit::text_row(ui, "Description", &mut desc).changed() {
                let next = (!desc.trim().is_empty()).then_some(desc);
                if next != loaded.spec.description {
                    loaded.spec.description = next;
                    loaded.dirty = true;
                }
            }
        }

        let (board_count, ic_count, err_count, warn_count, passed, dirty) = loaded_summary;
        let status_text = if board_count == 0 {
            "Empty — add a board to solve".to_owned()
        } else if passed && warn_count == 0 {
            format!("PASS · 0 errors · 0 warnings{}", if dirty { " · unsaved" } else { "" })
        } else if passed {
            format!(
                "PASS with {warn_count} warning(s){}",
                if dirty { " · unsaved" } else { "" }
            )
        } else {
            format!(
                "FAIL · {err_count} error(s) · {warn_count} warning(s){}",
                if dirty { " · unsaved" } else { "" }
            )
        };
        kit::value_row(ui, "Verification", &status_text);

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
                        if let Some(loaded) = &state.loaded {
                            render_erc_tab(ui, loaded);
                        }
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
                        .build_interconnect()
                        .and_then(|ic| state.upsert_interconnect(draft.editing_id.as_deref(), ic))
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
                let mate_desc = match &entry.placement {
                    BoardPlacement::Explicit { origin_nm, .. } => format!(
                        "Root / Explicit @ ({:.1}, {:.1}, {:.1}) mm",
                        origin_nm[0].to_mm_f64(),
                        origin_nm[1].to_mm_f64(),
                        origin_nm[2].to_mm_f64(),
                    ),
                    BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                        parent_board,
                        parent_connector,
                        child_connector,
                        mated_height_nm,
                        face_to_face,
                        ..
                    }) => format!(
                        "↳ Stacked over {parent_board}.{parent_connector} ↔ {child_connector} @ {:.2} mm{}",
                        mated_height_nm.to_mm_f64(),
                        if *face_to_face { " (face-to-face)" } else { "" },
                    ),
                    BoardPlacement::Mate(MateConstraint::RightAngle {
                        parent_board,
                        parent_connector,
                        child_connector,
                        angle_mdeg,
                        ..
                    }) => format!(
                        "↳ Right-angle {:.1}° on {parent_board}.{parent_connector} ↔ {child_connector}",
                        angle_mdeg.to_degrees_f64(),
                    ),
                    BoardPlacement::Mate(MateConstraint::MountingBossOffset {
                        parent_board,
                        standoff_height_nm,
                        ..
                    }) => format!(
                        "↳ Mounting boss over {parent_board} @ {:.2} mm standoff",
                        standoff_height_nm.to_mm_f64()
                    ),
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
        state.mate_editor = Some(MateEditorDraft::from_entry(entry, &others));
    }
    if let Some(id) = remove_board_id
        && let Err(e) = state.remove_board(&id)
    {
        state.error = Some(e);
    }

    // Inline Mate Editor section
    let mut apply_mate: Option<(String, Result<BoardPlacement, String>)> = None;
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
        let parent_holes = board_mounting_holes_mm(loaded.projects.get(&draft.parent_board));
        let child_holes = board_mounting_holes_mm(loaded.projects.get(&board_id));

        kit::section(
            ui,
            "asm-mate-editor",
            &format!("Mate editor · {board_id}"),
            true,
            None,
            |ui| {
                let kinds = [
                    (MateKindChoice::Explicit, "Explicit XYZ + Euler".to_owned()),
                    (
                        MateKindChoice::StackedBoardToBoard,
                        "Stacked Board-to-Board".to_owned(),
                    ),
                    (
                        MateKindChoice::RightAngle,
                        "Right-Angle Connector".to_owned(),
                    ),
                    (
                        MateKindChoice::MountingBossOffset,
                        "Mounting Boss / Standoff".to_owned(),
                    ),
                ];
                kit::choice_row(ui, "Mate kind", &mut draft.kind, &kinds);

                match draft.kind {
                    MateKindChoice::Explicit => {
                        kit::text_row(ui, "Origin X (mm)", &mut draft.origin_mm[0]);
                        kit::text_row(ui, "Origin Y (mm)", &mut draft.origin_mm[1]);
                        kit::text_row(ui, "Origin Z (mm)", &mut draft.origin_mm[2]);
                        kit::text_row(ui, "Rotation X (deg)", &mut draft.rot_deg[0]);
                        kit::text_row(ui, "Rotation Y (deg)", &mut draft.rot_deg[1]);
                        kit::text_row(ui, "Rotation Z (deg)", &mut draft.rot_deg[2]);
                    }
                    MateKindChoice::StackedBoardToBoard => {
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
                            kit::note(ui, "Add another board to create a parent-child mate.");
                        }
                        connector_picker_row(
                            ui,
                            "Parent connector",
                            &mut draft.parent_connector,
                            &parent_conns,
                        );
                        connector_picker_row(
                            ui,
                            "Child connector",
                            &mut draft.child_connector,
                            &child_conns,
                        );
                        kit::text_row(ui, "Mated height (mm)", &mut draft.mated_height_mm);
                        kit::text_row(ui, "Rotation Z (deg)", &mut draft.mate_rotation_deg);
                        kit::check_row(ui, "Face-to-face", &mut draft.face_to_face);
                    }
                    MateKindChoice::RightAngle => {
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
                            kit::note(ui, "Add another board to create a parent-child mate.");
                        }
                        connector_picker_row(
                            ui,
                            "Parent connector",
                            &mut draft.parent_connector,
                            &parent_conns,
                        );
                        connector_picker_row(
                            ui,
                            "Child connector",
                            &mut draft.child_connector,
                            &child_conns,
                        );
                        kit::text_row(ui, "Offset X (mm)", &mut draft.right_angle_offset_mm[0]);
                        kit::text_row(ui, "Offset Y (mm)", &mut draft.right_angle_offset_mm[1]);
                        kit::text_row(ui, "Offset Z (mm)", &mut draft.right_angle_offset_mm[2]);
                        let axes = [
                            (FoldAxis::X, "X axis".to_owned()),
                            (FoldAxis::Y, "Y axis".to_owned()),
                        ];
                        kit::choice_row(ui, "Fold axis", &mut draft.fold_axis, &axes);
                        kit::text_row(ui, "Angle (deg)", &mut draft.angle_deg);
                    }
                    MateKindChoice::MountingBossOffset => {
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
                            kit::note(ui, "Add another board to create a parent-child mate.");
                        }
                        if !parent_holes.is_empty() {
                            let mut picked = usize::MAX;
                            let hole_opts: Vec<(usize, String)> = std::iter::once((
                                usize::MAX,
                                "Pick parent mounting hole…".to_owned(),
                            ))
                            .chain(
                                parent_holes
                                    .iter()
                                    .enumerate()
                                    .map(|(i, (label, _))| (i, label.clone())),
                            )
                            .collect();
                            if kit::choice_row(ui, "Parent hole", &mut picked, &hole_opts)
                                && let Some((_, pos)) = parent_holes.get(picked)
                            {
                                draft.parent_datum_mm = [
                                    format!("{:.3}", pos[0]),
                                    format!("{:.3}", pos[1]),
                                    format!("{:.3}", pos[2]),
                                ];
                            }
                        }
                        kit::text_row(ui, "Parent datum X (mm)", &mut draft.parent_datum_mm[0]);
                        kit::text_row(ui, "Parent datum Y (mm)", &mut draft.parent_datum_mm[1]);
                        kit::text_row(ui, "Parent datum Z (mm)", &mut draft.parent_datum_mm[2]);
                        if !child_holes.is_empty() {
                            let mut picked = usize::MAX;
                            let hole_opts: Vec<(usize, String)> = std::iter::once((
                                usize::MAX,
                                "Pick child mounting hole…".to_owned(),
                            ))
                            .chain(
                                child_holes
                                    .iter()
                                    .enumerate()
                                    .map(|(i, (label, _))| (i, label.clone())),
                            )
                            .collect();
                            if kit::choice_row(ui, "Child hole", &mut picked, &hole_opts)
                                && let Some((_, pos)) = child_holes.get(picked)
                            {
                                draft.child_datum_mm = [
                                    format!("{:.3}", pos[0]),
                                    format!("{:.3}", pos[1]),
                                    format!("{:.3}", pos[2]),
                                ];
                            }
                        }
                        kit::text_row(ui, "Child datum X (mm)", &mut draft.child_datum_mm[0]);
                        kit::text_row(ui, "Child datum Y (mm)", &mut draft.child_datum_mm[1]);
                        kit::text_row(ui, "Child datum Z (mm)", &mut draft.child_datum_mm[2]);
                        kit::text_row(ui, "Standoff height (mm)", &mut draft.standoff_height_mm);
                        kit::text_row(ui, "Rotation Z (deg)", &mut draft.mate_rotation_deg);
                    }
                }

                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Apply mate", Button::Primary).clicked() {
                        apply_mate = Some((board_id.clone(), draft.build_placement()));
                    }
                    if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                        close_mate = true;
                    }
                });
            },
        );
    }

    if let Some((board_id, built)) = apply_mate {
        match built.and_then(|p| state.apply_board_placement(&board_id, p)) {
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

    if loaded.spec.interconnects.is_empty() {
        kit::note(ui, "No interconnects declared in this assembly manifest.");
    } else {
        // Group resolved interconnects uniformly by `kind_label`.
        let mut by_id: BTreeMap<&str, &ResolvedInterconnect> = BTreeMap::new();
        for ric in &loaded.report.resolved_interconnects {
            by_id.insert(ric.id.as_str(), ric);
        }
        kit::section(
            ui,
            "asm-interconnects-list",
            "Declared interconnects",
            true,
            Some(loaded.spec.interconnects.len()),
            |ui| {
                for ic in &loaded.spec.interconnects {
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
        && let Some(ic) = loaded.spec.interconnects.iter().find(|ic| ic.id() == id)
    {
        state.ic_editor = Some(InterconnectEditorDraft::from_interconnect(ic, loaded));
    }
    if let Some(id) = delete_id
        && let Err(e) = state.remove_interconnect(&id)
    {
        state.error = Some(e);
    }

    // Inline Add / Edit Interconnect Form
    let mut save_ic: Option<(Option<String>, Result<Interconnect, String>)> = None;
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
            Some(orig) => format!("Edit interconnect · {orig}"),
            None => "New interconnect".to_owned(),
        };

        kit::section(ui, "asm-ic-editor", &heading, true, None, |ui| {
            let kinds = [
                (
                    InterconnectKindChoice::WireHarness,
                    "Wire Harness (JST jumper cable)".to_owned(),
                ),
                (
                    InterconnectKindChoice::FfcRibbon,
                    "FFC / FPC Ribbon".to_owned(),
                ),
                (
                    InterconnectKindChoice::BoardToBoard,
                    "Board-to-Board Header".to_owned(),
                ),
            ];
            kit::choice_row(ui, "Type", &mut draft.kind, &kinds);
            kit::text_row(ui, "ID", &mut draft.id);

            match draft.kind {
                InterconnectKindChoice::BoardToBoard => {
                    if !board_opts.is_empty() {
                        kit::choice_row(ui, "Board A", &mut draft.board_a, &board_opts);
                        connector_picker_row(ui, "Connector A", &mut draft.connector_a, &conns_a);
                        kit::choice_row(ui, "Board B", &mut draft.board_b, &board_opts);
                        connector_picker_row(ui, "Connector B", &mut draft.connector_b, &conns_b);
                    }
                    let maps = [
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
                    }
                    let sides = [
                        (ContactSide::TopContact, "Top contact".to_owned()),
                        (ContactSide::BottomContact, "Bottom contact".to_owned()),
                    ];
                    kit::choice_row(ui, "Contact side A", &mut draft.contact_side_a, &sides);
                    if !board_opts.is_empty() {
                        kit::choice_row(ui, "Board B", &mut draft.board_b, &board_opts);
                        connector_picker_row(ui, "Connector B", &mut draft.connector_b, &conns_b);
                    }
                    kit::choice_row(ui, "Contact side B", &mut draft.contact_side_b, &sides);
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
                    kit::text_row(ui, "Pin count", &mut draft.pin_count);
                    kit::text_row(ui, "Pitch (mm)", &mut draft.pitch_mm);
                    kit::text_row(ui, "Nominal length (mm)", &mut draft.nominal_length_mm);
                    kit::text_row(ui, "Min bend radius (mm)", &mut draft.min_bend_radius_mm);
                    kit::check_row(ui, "Expect Pin 1 → Pin 1", &mut draft.expect_pin1_to_pin1);
                    kit::check_row(ui, "Isolated", &mut draft.isolated);

                    // Live Straight vs FLIPPED! feedback from the real assembly FFC solver.
                    if let Ok(ffc_link) = draft.build_ffc_link() {
                        let refs: BTreeMap<String, &Project> = loaded
                            .projects
                            .iter()
                            .map(|(k, v)| (k.clone(), v))
                            .collect();
                        match ResolvedFfc::resolve(&ffc_link, &loaded.resolved, &refs) {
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
                                from_pin: next.to_string(),
                                to_board: draft.board_b.clone(),
                                to_connector: draft.connector_b.clone(),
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
        match built.and_then(|ic| state.upsert_interconnect(editing_id.as_deref(), ic)) {
            Ok(()) => state.ic_editor = None,
            Err(e) => state.error = Some(e),
        }
    } else if close_ic {
        state.ic_editor = None;
    }
}

fn render_erc_tab(ui: &mut egui::Ui, loaded: &LoadedAssembly) {
    let errors: Vec<_> = loaded.report.errors().collect();
    let warnings: Vec<_> = loaded.report.warnings().collect();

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
                for f in errors {
                    let mut text = f.message.clone();
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::refusal_wrapped(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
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
                for f in warnings {
                    let mut text = f.message.clone();
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::warning_row(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
                }
            }
        },
    );

    let _ = FindingSeverity::Error;
    kit::section(
        ui,
        "asm-cross-nets",
        "Cross-board nets",
        false,
        Some(loaded.report.cross_board_nets.len()),
        |ui| {
            for net in &loaded.report.cross_board_nets {
                let members: Vec<String> = net
                    .members
                    .iter()
                    .map(|m| format!("{}:{}", m.board_id, m.net_name))
                    .collect();
                kit::value_row(ui, &net.canonical_name, &members.join(" ↔ "));
            }
        },
    );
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

    kit::actions(ui, |ui| {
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
            let can_panelize = !plan_stale;
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Preview Mixed Panel", Button::Normal).clicked()
                    && let Err(e) = state.preview_mixed_panel()
                {
                    state.error = Some(e);
                }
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
            .interconnects
            .iter()
            .any(|ic| matches!(ic, Interconnect::WireHarness(_)))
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
                ui.add_enabled_ui(has_boards, |ui| {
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
                ui.add_enabled_ui(has_harnesses, |ui| {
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

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::{BoardEntry, BoardPlacement};
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use sparksmith_core::units::{Angle, Nm, PointNm};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn write_demo_board(path: &Path, name: &str, w_mm: f64, h_mm: f64) -> TestResult {
        let mut proj = Engine::demo()?.project().clone();
        proj.name = name.into();
        proj.board_size = PointNm::from_mm_f64_rounded([w_mm, h_mm])?;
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
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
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
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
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
            out_dir
                .join("sensor-rig-mixed-panel/sensor-rig-odb.tgz")
                .is_file()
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

        write_demo_board(&p1, "Controller", 45.0, 35.0)?;
        write_demo_board(&p2, "Sensor", 30.0, 25.0)?;

        let mut state = AssemblyInspectorState {
            open: true,
            ..Default::default()
        };
        state.new_assembly("authored-rig");
        let b1 = state.add_board_from_path(p1)?;
        let b2 = state.add_board_from_path(p2)?;

        // Edit mate to MountingBossOffset (spacer-bolt standoff)
        state.apply_board_placement(
            &b2,
            BoardPlacement::Mate(MateConstraint::MountingBossOffset {
                parent_board: b1.clone(),
                parent_datum_nm: [Nm::new(5_000_000)?, Nm::new(5_000_000)?, Nm::ZERO],
                child_datum_nm: [Nm::new(5_000_000)?, Nm::new(5_000_000)?, Nm::ZERO],
                standoff_height_nm: Nm::new(12_000_000)?,
                rotation_mdeg: Angle::ZERO,
            }),
        )?;

        // Discover real placed designators on the demo boards so wire harness resolves cleanly.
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

        // Add Wire Harness (JST jumper cable) interconnect
        let harness = Interconnect::WireHarness(WireHarnessLink {
            id: "jst-link".into(),
            name: "JST Power & Signal".into(),
            wires: vec![
                HarnessWire {
                    wire_id: "W1".into(),
                    from_board: b1.clone(),
                    from_connector: conn1.clone(),
                    from_pin: "1".into(),
                    to_board: b2.clone(),
                    to_connector: conn2.clone(),
                    to_pin: "1".into(),
                    awg: 26,
                    color: "RED".into(),
                    signal_hint: None,
                    waypoints_override_nm: None,
                    conductor_kind: ConductorKind::DiscreteWire,
                },
                HarnessWire {
                    wire_id: "W2".into(),
                    from_board: b1.clone(),
                    from_connector: conn1.clone(),
                    from_pin: "2".into(),
                    to_board: b2.clone(),
                    to_connector: conn2.clone(),
                    to_pin: "2".into(),
                    awg: 26,
                    color: "BLK".into(),
                    signal_hint: None,
                    waypoints_override_nm: None,
                    conductor_kind: ConductorKind::DiscreteWire,
                },
            ],
            route_waypoints_nm: Vec::new(),
            extra_termination_length_nm: Nm::new(10_000_000)?,
            sleeve: Some("PET 3mm".into()),
            isolated: false,
        });
        state.upsert_interconnect(None, harness)?;

        // Save authored Layout B manifest & verify round-trip reload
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
        assert_eq!(reloaded.spec.interconnects.len(), 1);
        Ok(())
    }
}
