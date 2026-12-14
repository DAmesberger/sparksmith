//! Multi-board parametric assembly document schema (`.sparksmith-asm.json`).
//!
//! Every stored length is an integer nanometre ([`Nm`]) and every stored angle
//! is an integer millidegree ([`Angle`]) or exact quarter-turn degree.
//! All types are pure and wasm-compatible (no filesystem or UI dependencies).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::units::{Angle, Nm};
use std::collections::BTreeSet;

/// Current `.sparksmith-asm.json` schema version.
pub const ASSEMBLY_SCHEMA_VERSION: u32 = 1;
/// Maximum child boards in one assembly.
pub const MAX_ASSEMBLY_BOARDS: usize = 64;
/// Maximum interconnects in one assembly.
pub const MAX_INTERCONNECTS: usize = 256;
/// Maximum wires in a single wire harness.
pub const MAX_HARNESS_WIRES: usize = 512;
/// Maximum waypoints per routed harness or wire.
pub const MAX_ROUTE_WAYPOINTS: usize = 128;
/// Maximum flex bend regions or stiffener zones per board.
pub const MAX_FLEX_ZONES: usize = 64;
/// Maximum string field length.
pub const MAX_TEXT_BYTES: usize = 1024;

/// Top-level multi-board parametric assembly manifest (`.sparksmith-asm.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblySpec {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Child boards participating in this assembly.
    pub boards: Vec<BoardEntry>,
    /// Optional linked SolidCraft mechanical design reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_mechanical: Option<LinkedMechanicalRef>,
    /// Electrical & mechanical interconnects joining child boards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interconnects: Vec<Interconnect>,
    /// Minimum 3D mechanical clearance between non-mated boards/bodies in nm
    /// (defaults to 0.50 mm when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_clearance_nm: Option<Nm>,
    /// Optional defaults for combining this assembly's boards onto one shared
    /// mixed-board fabrication panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_defaults: Option<AssemblyPanelDefaults>,
}

fn default_schema_version() -> u32 {
    ASSEMBLY_SCHEMA_VERSION
}

impl AssemblySpec {
    /// Structural validation of ids, bounds, references, and positive dimensions.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != ASSEMBLY_SCHEMA_VERSION {
            return Err(format!(
                "assembly: unsupported schema_version {} (expected {ASSEMBLY_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        check_text("name", &self.name, true)?;
        if let Some(desc) = &self.description {
            check_text("description", desc, false)?;
        }
        if self.boards.is_empty() || self.boards.len() > MAX_ASSEMBLY_BOARDS {
            return Err(format!(
                "assembly: must contain 1–{MAX_ASSEMBLY_BOARDS} boards"
            ));
        }
        let mut board_ids = BTreeSet::new();
        for b in &self.boards {
            check_text("board.id", &b.id, true)?;
            if !board_ids.insert(b.id.as_str()) {
                return Err(format!("assembly: duplicate board id '{}'", b.id));
            }
            check_text("board.project_path", &b.project_path, true)?;
            if let Some(t) = &b.title {
                check_text("board.title", t, false)?;
            }
            if let Some(p) = &b.prefix {
                check_text("board.prefix", p, true)?;
            }
            if let Some(th) = b.thickness_override_nm
                && th.get() <= 0
            {
                return Err(format!(
                    "assembly: board '{}' thickness_override_nm must be positive",
                    b.id
                ));
            }
            b.substrate.validate(&b.id)?;
        }
        // Check mate parent references exist.
        for b in &self.boards {
            if let BoardPlacement::Mate(mate) = &b.placement {
                let parent = mate.parent_board();
                if parent == b.id {
                    return Err(format!("assembly: board '{}' cannot mate to itself", b.id));
                }
                if !board_ids.contains(parent) {
                    return Err(format!(
                        "assembly: board '{}' references unknown parent board '{parent}'",
                        b.id
                    ));
                }
                mate.validate(&b.id)?;
            }
        }

        if self.interconnects.len() > MAX_INTERCONNECTS {
            return Err(format!(
                "assembly: at most {MAX_INTERCONNECTS} interconnects allowed"
            ));
        }
        let mut ic_ids = BTreeSet::new();
        for ic in &self.interconnects {
            let id = ic.id();
            check_text("interconnect.id", id, true)?;
            if !ic_ids.insert(id) {
                return Err(format!("assembly: duplicate interconnect id '{id}'"));
            }
            ic.validate(&board_ids)?;
        }
        if let Some(c) = self.min_clearance_nm
            && c.get() < 0
        {
            return Err("assembly: min_clearance_nm cannot be negative".into());
        }
        Ok(())
    }

    /// Look up a board entry by id.
    pub fn board(&self, id: &str) -> Option<&BoardEntry> {
        self.boards.iter().find(|b| b.id == id)
    }
}

/// One child board in a multi-board assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardEntry {
    /// Stable board identifier (e.g. `"mainboard"`, `"daughterboard"`, `"ui"`).
    pub id: String,
    /// Optional human-readable title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Short designator prefix used in unified BOM and mixed panelization
    /// (defaults to `id`, e.g. `"B1"` -> `"B1:U1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Path to the child `.sparksmith` project file (relative to the assembly
    /// file or absolute).
    pub project_path: String,
    /// 3D placement in assembly coordinates (explicit transform or parametric mate).
    pub placement: BoardPlacement,
    /// Optional PCB laminate thickness override in nm (defaults to the child
    /// project's stackup thickness).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thickness_override_nm: Option<Nm>,
    /// Substrate construction: standard rigid PCB, all-flex (FPC) circuit, or
    /// rigid-flex circuit with parametric 3D bend regions and stiffener zones.
    #[serde(default, skip_serializing_if = "BoardSubstrate::is_rigid")]
    pub substrate: BoardSubstrate,
}

/// Substrate construction mode for a child [`BoardEntry`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoardSubstrate {
    #[default]
    Rigid,
    Flex {
        #[serde(default = "default_flex_thickness")]
        thickness_nm: Nm,
        #[serde(default)]
        bend_regions: Vec<FlexBendRegion>,
        #[serde(default)]
        stiffeners: Vec<FlexStiffenerZone>,
    },
    RigidFlex {
        #[serde(default)]
        bend_regions: Vec<FlexBendRegion>,
        #[serde(default)]
        stiffeners: Vec<FlexStiffenerZone>,
    },
}

fn default_flex_thickness() -> Nm {
    Nm::try_new(150_000).unwrap_or(Nm::ZERO)
}

impl BoardSubstrate {
    pub fn is_rigid(&self) -> bool {
        matches!(self, Self::Rigid)
    }

    pub fn bend_regions(&self) -> &[FlexBendRegion] {
        match self {
            Self::Rigid => &[],
            Self::Flex { bend_regions, .. } | Self::RigidFlex { bend_regions, .. } => bend_regions,
        }
    }

    pub fn stiffeners(&self) -> &[FlexStiffenerZone] {
        match self {
            Self::Rigid => &[],
            Self::Flex { stiffeners, .. } | Self::RigidFlex { stiffeners, .. } => stiffeners,
        }
    }

    pub fn flex_thickness_nm(&self) -> Option<Nm> {
        match self {
            Self::Flex { thickness_nm, .. } => Some(*thickness_nm),
            Self::Rigid | Self::RigidFlex { .. } => None,
        }
    }

    fn validate(&self, board_id: &str) -> Result<(), String> {
        match self {
            Self::Rigid => Ok(()),
            Self::Flex {
                thickness_nm,
                bend_regions,
                stiffeners,
            } => {
                if thickness_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: flex board '{board_id}' thickness_nm must be positive"
                    ));
                }
                validate_flex_zones(board_id, bend_regions, stiffeners)
            }
            Self::RigidFlex {
                bend_regions,
                stiffeners,
            } => validate_flex_zones(board_id, bend_regions, stiffeners),
        }
    }
}

fn validate_flex_zones(
    board_id: &str,
    bend_regions: &[FlexBendRegion],
    stiffeners: &[FlexStiffenerZone],
) -> Result<(), String> {
    if bend_regions.len() > MAX_FLEX_ZONES {
        return Err(format!(
            "assembly: board '{board_id}' exceeds {MAX_FLEX_ZONES} bend_regions"
        ));
    }
    if stiffeners.len() > MAX_FLEX_ZONES {
        return Err(format!(
            "assembly: board '{board_id}' exceeds {MAX_FLEX_ZONES} stiffeners"
        ));
    }
    let mut bend_ids = BTreeSet::new();
    for b in bend_regions {
        check_text("bend_region.id", &b.id, true)?;
        if !bend_ids.insert(b.id.as_str()) {
            return Err(format!(
                "assembly: board '{board_id}' has duplicate bend_region id '{}'",
                b.id
            ));
        }
        if b.bend_radius_nm.get() <= 0 {
            return Err(format!(
                "assembly: board '{board_id}' bend_region '{}' bend_radius_nm must be positive",
                b.id
            ));
        }
        if let Some(min_r) = b.min_bend_radius_nm
            && min_r.get() <= 0
        {
            return Err(format!(
                "assembly: board '{board_id}' bend_region '{}' min_bend_radius_nm must be positive",
                b.id
            ));
        }
    }
    let mut stiffener_ids = BTreeSet::new();
    for s in stiffeners {
        check_text("stiffener.id", &s.id, true)?;
        if !stiffener_ids.insert(s.id.as_str()) {
            return Err(format!(
                "assembly: board '{board_id}' has duplicate stiffener id '{}'",
                s.id
            ));
        }
        if s.size_nm[0].get() <= 0 || s.size_nm[1].get() <= 0 {
            return Err(format!(
                "assembly: board '{board_id}' stiffener '{}' size_nm must be positive",
                s.id
            ));
        }
        if s.thickness_nm.get() <= 0 {
            return Err(format!(
                "assembly: board '{board_id}' stiffener '{}' thickness_nm must be positive",
                s.id
            ));
        }
        check_text("stiffener.material", &s.material, true)?;
    }
    Ok(())
}

/// Parametric cylindrical bend region on a flex or rigid-flex board substrate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FlexBendRegion {
    pub id: String,
    /// Point on the in-plane bend line in board local coordinates (nm).
    pub axis_origin_nm: [Nm; 2],
    /// Direction of the in-plane bend line in the board XY plane (millidegrees).
    pub axis_dir_mdeg: Angle,
    /// Cylindrical neutral-axis bend radius (nm).
    pub bend_radius_nm: Nm,
    /// Signed bend angle in millidegrees (positive bends toward +Z, negative toward -Z).
    pub bend_angle_mdeg: Angle,
    /// Optional manufacturer minimum bend radius in nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bend_radius_nm: Option<Nm>,
}

/// Rectangular mechanical stiffener laminated onto a flex or rigid-flex board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FlexStiffenerZone {
    pub id: String,
    /// Bottom-left corner of the stiffener zone in board local coordinates (nm).
    pub origin_nm: [Nm; 2],
    /// Width and height `[w, h]` of the stiffener zone (nm).
    pub size_nm: [Nm; 2],
    /// Stiffener laminate thickness (nm).
    pub thickness_nm: Nm,
    /// Stiffener material (e.g. `"FR4"`, `"PI"`, `"SUS304"`).
    pub material: String,
}

impl BoardEntry {
    pub fn effective_prefix(&self) -> &str {
        self.prefix.as_deref().unwrap_or(self.id.as_str())
    }
}

/// How a child board is positioned in 3D assembly coordinates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoardPlacement {
    /// Explicit rigid 3D transform in assembly coordinates: translation in nm
    /// and intrinsic X → Y → Z Euler angles in millidegrees.
    Explicit {
        origin_nm: [Nm; 3],
        #[serde(default)]
        rotation_mdeg: [Angle; 3],
    },
    /// Parametric SolidCraft-style 3D mate relative to another board in the assembly.
    Mate(MateConstraint),
}

/// Parametric 3D mate constraint positioning a child board relative to a parent board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mate_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MateConstraint {
    /// Parallel stacked mezzanine / board-to-board header mate aligning
    /// `child_connector` over `parent_connector` with a specified board-to-board
    /// mated stack height (`mated_height_nm`, measured from parent seating plane
    /// to child seating plane).
    StackedBoardToBoard {
        parent_board: String,
        parent_connector: String,
        child_connector: String,
        mated_height_nm: Nm,
        /// In-plane rotation around Z (degrees, typically 0/90/180/270).
        #[serde(default)]
        rotation_deg: i32,
        /// When `true`, child board is flipped 180° around X so its Top face
        /// faces the parent board's Top face (face-to-face mezzanine).
        #[serde(default)]
        face_to_face: bool,
    },
    /// Right-angle (90°) board-to-board connector mate placing the child board
    /// orthogonal to the parent board along the parent connector's axis.
    RightAngle {
        parent_board: String,
        parent_connector: String,
        child_connector: String,
        /// Fine offset from the mated connector anchor in parent frame (nm).
        #[serde(default)]
        offset_nm: [Nm; 3],
        /// Which axis the child board folds up around (`x` or `y`, default `x`).
        #[serde(default)]
        fold_axis: FoldAxis,
        /// Tilt angle in degrees (defaults to 90°).
        #[serde(default = "default_90")]
        angle_deg: i32,
    },
    /// Mounting-boss / standoff offset aligning a child datum point above a
    /// parent mounting datum point by `standoff_height_nm`.
    MountingBossOffset {
        parent_board: String,
        parent_datum_nm: [Nm; 3],
        child_datum_nm: [Nm; 3],
        standoff_height_nm: Nm,
        #[serde(default)]
        rotation_deg: i32,
    },
}

fn default_90() -> i32 {
    90
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FoldAxis {
    #[default]
    X,
    Y,
}

impl MateConstraint {
    pub fn parent_board(&self) -> &str {
        match self {
            Self::StackedBoardToBoard { parent_board, .. }
            | Self::RightAngle { parent_board, .. }
            | Self::MountingBossOffset { parent_board, .. } => parent_board,
        }
    }

    fn validate(&self, board_id: &str) -> Result<(), String> {
        match self {
            Self::StackedBoardToBoard {
                parent_connector,
                child_connector,
                mated_height_nm,
                ..
            } => {
                check_text("parent_connector", parent_connector, true)?;
                check_text("child_connector", child_connector, true)?;
                if mated_height_nm.get() == 0 {
                    return Err(format!(
                        "assembly: board '{board_id}' stacked mate requires non-zero mated_height_nm"
                    ));
                }
            }
            Self::RightAngle {
                parent_connector,
                child_connector,
                ..
            } => {
                check_text("parent_connector", parent_connector, true)?;
                check_text("child_connector", child_connector, true)?;
            }
            Self::MountingBossOffset {
                standoff_height_nm, ..
            } => {
                if standoff_height_nm.get() == 0 {
                    return Err(format!(
                        "assembly: board '{board_id}' mounting_boss_offset requires non-zero standoff_height_nm"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Reference to a linked SolidCraft mechanical design (`.solidcraft`) and its
/// optional inner envelope bounds for mechanical clearance checking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkedMechanicalRef {
    pub design_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional inner keep-in volume `[min, max]` in assembly nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_bounds_nm: Option<[[Nm; 3]; 2]>,
}

/// Optional per-board panelization defaults for exporting an assembly's boards
/// onto one shared mixed-board fabrication panel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyPanelDefaults {
    /// Copies of each board per panel (`board_id -> count`, defaults to 1).
    #[serde(default)]
    pub counts: std::collections::BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_x_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_y_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_width_nm: Option<Nm>,
}

/// An electrical (and optionally mechanical) interconnect joining boards in an assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Interconnect {
    BoardToBoard(BoardToBoardLink),
    FfcRibbon(FfcRibbonLink),
    WireHarness(WireHarnessLink),
}

impl Interconnect {
    pub fn id(&self) -> &str {
        match self {
            Self::BoardToBoard(l) => &l.id,
            Self::FfcRibbon(l) => &l.id,
            Self::WireHarness(l) => &l.id,
        }
    }

    fn validate(&self, board_ids: &BTreeSet<&str>) -> Result<(), String> {
        match self {
            Self::BoardToBoard(l) => {
                check_board_ref("board_a", &l.board_a, board_ids)?;
                check_board_ref("board_b", &l.board_b, board_ids)?;
                check_text("connector_a", &l.connector_a, true)?;
                check_text("connector_b", &l.connector_b, true)?;
                if let PinMapMode::Explicit(pairs) = &l.pin_map
                    && pairs.is_empty()
                {
                    return Err(format!(
                        "assembly: board_to_board '{}' explicit pin_map cannot be empty",
                        l.id
                    ));
                }
            }
            Self::FfcRibbon(l) => {
                check_board_ref("board_a", &l.board_a, board_ids)?;
                check_board_ref("board_b", &l.board_b, board_ids)?;
                check_text("connector_a", &l.connector_a, true)?;
                check_text("connector_b", &l.connector_b, true)?;
                if l.pin_count == 0 || l.pin_count > 256 {
                    return Err(format!("assembly: ffc '{}' pin_count must be 1–256", l.id));
                }
                if l.pitch_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: ffc '{}' pitch_nm must be positive",
                        l.id
                    ));
                }
                if l.thickness_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: ffc '{}' thickness_nm must be positive",
                        l.id
                    ));
                }
                if l.min_bend_radius_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: ffc '{}' min_bend_radius_nm must be positive",
                        l.id
                    ));
                }
                if let Some(len) = l.nominal_length_nm
                    && len.get() <= 0
                {
                    return Err(format!(
                        "assembly: ffc '{}' nominal_length_nm must be positive",
                        l.id
                    ));
                }
            }
            Self::WireHarness(l) => {
                check_text("harness.name", &l.name, true)?;
                if let Some(sleeve) = &l.sleeve {
                    check_text("harness.sleeve", sleeve, false)?;
                }
                if l.wires.is_empty() || l.wires.len() > MAX_HARNESS_WIRES {
                    return Err(format!(
                        "assembly: wire_harness '{}' must contain 1–{MAX_HARNESS_WIRES} wires",
                        l.id
                    ));
                }
                if l.route_waypoints_nm.len() > MAX_ROUTE_WAYPOINTS {
                    return Err(format!(
                        "assembly: wire_harness '{}' exceeds {MAX_ROUTE_WAYPOINTS} waypoints",
                        l.id
                    ));
                }
                let mut wire_ids = BTreeSet::new();
                for w in &l.wires {
                    check_text("wire.wire_id", &w.wire_id, true)?;
                    if !wire_ids.insert(w.wire_id.as_str()) {
                        return Err(format!(
                            "assembly: wire_harness '{}' has duplicate wire_id '{}'",
                            l.id, w.wire_id
                        ));
                    }
                    check_board_ref("wire.from_board", &w.from_board, board_ids)?;
                    check_board_ref("wire.to_board", &w.to_board, board_ids)?;
                    check_text("wire.from_connector", &w.from_connector, true)?;
                    check_text("wire.to_connector", &w.to_connector, true)?;
                    check_text("wire.from_pin", &w.from_pin, true)?;
                    check_text("wire.to_pin", &w.to_pin, true)?;
                    if w.awg == 0 || w.awg > 40 {
                        return Err(format!(
                            "assembly: wire '{}' AWG {} out of range (1–40)",
                            w.wire_id, w.awg
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Pin-mapping mode for a direct board-to-board mated connector pair.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", content = "pairs", rename_all = "snake_case")]
pub enum PinMapMode {
    /// Pin 1 ↔ Pin 1, Pin 2 ↔ Pin 2, …
    #[default]
    OneToOne,
    /// Pin 1 ↔ Pin N, Pin 2 ↔ Pin N-1, …
    Reversed,
    /// Explicit `(pin_a, pin_b)` pin-number/name pairs.
    Explicit(Vec<(String, String)>),
}

/// Direct board-to-board mated connector link (mezzanine header, right-angle header).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardToBoardLink {
    pub id: String,
    pub board_a: String,
    pub connector_a: String,
    pub board_b: String,
    pub connector_b: String,
    #[serde(default)]
    pub pin_map: PinMapMode,
    /// Set `true` when this link intentionally carries no signals requiring a
    /// shared return path (e.g., isolated optical/relay coil).
    #[serde(default)]
    pub isolated: bool,
}

/// Contact-side orientation of a ZIF FFC/FPC connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContactSide {
    /// Contacts on the top side of the FFC slot (away from the PCB surface).
    TopContact,
    /// Contacts on the bottom side of the FFC slot (facing the PCB surface).
    BottomContact,
}

/// Standard FFC/FPC cable contact arrangement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FfcCableType {
    /// Type-A (same-side contacts): exposed conductors on the SAME face at both ends.
    SameSideTypeA,
    /// Type-D (opposite-side contacts): exposed conductors on OPPOSITE faces at the two ends.
    OppositeSideTypeD,
}

/// FFC/FPC flat-flex ribbon interconnect between two board connectors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FfcRibbonLink {
    pub id: String,
    pub board_a: String,
    pub connector_a: String,
    pub contact_side_a: ContactSide,
    pub board_b: String,
    pub connector_b: String,
    pub contact_side_b: ContactSide,
    pub cable_type: FfcCableType,
    pub pin_count: u32,
    pub pitch_nm: Nm,
    /// Ribbon thickness in nm (typical 0.30 mm = 300_000 nm).
    #[serde(default = "default_ffc_thickness")]
    pub thickness_nm: Nm,
    /// Manufacturer minimum bend radius in nm (typical 3–10× thickness, e.g. 2.0 mm).
    pub min_bend_radius_nm: Nm,
    /// Ordered / nominal ribbon length in nm (checked against geometric minimum).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nominal_length_nm: Option<Nm>,
    /// Extra insertion + service slack added to minimum required length (default 8 mm).
    #[serde(default = "default_ffc_slack")]
    pub slack_nm: Nm,
    /// Optional manufacturer part number for BOM roll-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_number: Option<String>,
    /// Optional explicit expectation that pin 1 of A maps to pin 1 of B
    /// (defaults to `true`, so an unintended `pin 1 <-> pin N` flip is flagged).
    #[serde(default = "default_true")]
    pub expect_pin1_to_pin1: bool,
    #[serde(default)]
    pub isolated: bool,
}

fn default_ffc_thickness() -> Nm {
    Nm::try_new(300_000).unwrap_or(Nm::ZERO)
}

fn default_ffc_slack() -> Nm {
    Nm::try_new(8_000_000).unwrap_or(Nm::ZERO)
}

fn default_true() -> bool {
    true
}

/// Physical conductor construction for a wire/cable inside a [`WireHarnessLink`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConductorKind {
    #[default]
    DiscreteWire,
    TwistedPair,
    CoaxialShielded,
}

/// One individual conductor inside a [`WireHarnessLink`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessWire {
    pub wire_id: String,
    pub from_board: String,
    pub from_connector: String,
    pub from_pin: String,
    pub to_board: String,
    pub to_connector: String,
    pub to_pin: String,
    /// American Wire Gauge (e.g., 22, 24, 26).
    pub awg: u8,
    /// Wire insulation color (e.g., `"RED"`, `"BLK"`, `"WHT"`).
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_hint: Option<String>,
    /// Optional per-wire 3D waypoints overriding the harness trunk waypoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waypoints_override_nm: Option<Vec<[Nm; 3]>>,
    /// Conductor construction (discrete wire, twisted pair, or shielded coaxial).
    #[serde(default)]
    pub conductor_kind: ConductorKind,
}

/// Multi-conductor point-to-point wire/cable harness with 3D routed path waypoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireHarnessLink {
    pub id: String,
    pub name: String,
    pub wires: Vec<HarnessWire>,
    /// Shared trunk 3D waypoints in assembly coordinates (nm).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_waypoints_nm: Vec<[Nm; 3]>,
    /// Extra strip/crimp/service allowance per wire in nm (defaults to 10 mm).
    #[serde(default = "default_termination_allowance")]
    pub extra_termination_length_nm: Nm,
    /// Optional outer protective sleeve / jacket specification (e.g. `"PET Braided 4mm"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeve: Option<String>,
    #[serde(default)]
    pub isolated: bool,
}

fn default_termination_allowance() -> Nm {
    Nm::try_new(10_000_000).unwrap_or(Nm::ZERO)
}

fn check_text(field: &str, value: &str, non_empty: bool) -> Result<(), String> {
    if (non_empty && value.is_empty())
        || value.len() > MAX_TEXT_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(format!(
            "assembly: field '{field}' must be {}bounded printable text",
            if non_empty { "non-empty " } else { "" }
        ));
    }
    Ok(())
}

fn check_board_ref(field: &str, board_id: &str, board_ids: &BTreeSet<&str>) -> Result<(), String> {
    if !board_ids.contains(board_id) {
        return Err(format!(
            "assembly: '{field}' references unknown board '{board_id}'"
        ));
    }
    Ok(())
}
