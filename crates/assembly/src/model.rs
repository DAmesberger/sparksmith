//! Multi-board parametric assembly document schema v1 (`.sparksmith-asm.json`).
//!
//! Every stored length is an integer nanometre ([`Nm`]) and every stored angle
//! is an integer millidegree ([`Angle`] or [`SignedAngle`]).
//! All types are pure and wasm-compatible (no filesystem or UI dependencies).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::format::validate_board_slug;
use sparksmith_core::geometry::Transform3;
use sparksmith_core::model::Layer;
use sparksmith_core::model::board::BoardFeatureId;
use sparksmith_core::units::{Angle, Nm, SignedAngle};
use std::collections::{BTreeMap, BTreeSet};

/// Layout B format identifier for Sparksmith multi-board assembly documents.
pub const ASSEMBLY_FORMAT: &str = "sparksmith/assembly";
/// Current `.sparksmith-asm.json` / `assemblies/*.json` format version (v1 — port-centric).
pub const ASSEMBLY_FORMAT_VERSION: u32 = 1;
/// Maximum child boards in one assembly.
pub const MAX_ASSEMBLY_BOARDS: usize = 64;
/// Maximum linked mechanical designs in one assembly.
pub const MAX_LINKED_MECHANICALS: usize = 64;
/// Maximum mechanical mates in one assembly.
pub const MAX_ASSEMBLY_MATES: usize = 512;
/// Maximum electrical/physical connections in one assembly.
pub const MAX_ASSEMBLY_CONNECTIONS: usize = 256;
/// Maximum cross-board net bridges in one assembly.
pub const MAX_NET_BRIDGES: usize = 512;
/// Maximum wires in a single cable harness.
pub const MAX_HARNESS_WIRES: usize = 512;
/// Maximum waypoints per routed FFC or cable harness.
pub const MAX_ROUTE_WAYPOINTS: usize = 128;
/// Maximum flex bend regions or stiffener zones per board.
pub const MAX_FLEX_ZONES: usize = 64;
/// Maximum string field length.
pub const MAX_TEXT_BYTES: usize = 1024;

/// Top-level multi-board parametric assembly manifest (v1 port-centric JSON document).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblySpec {
    /// Format tag (always [`ASSEMBLY_FORMAT`] = `"sparksmith/assembly"`).
    #[serde(default = "default_assembly_format")]
    pub format: String,
    /// Format version (always [`ASSEMBLY_FORMAT_VERSION`] = `1`).
    #[serde(default = "default_assembly_version")]
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Child boards participating in this assembly.
    pub boards: Vec<BoardEntry>,
    /// Linked mechanical 3D designs (`.sc`, `.solidcraft`, `.step`, `.glb`) participating
    /// in this assembly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_mechanicals: Vec<LinkedMechanicalRef>,
    /// First-class mechanical mates between compatible ports (B2B, standoff↔hole,
    /// board↔enclosure boss, right-angle headers, etc.).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mates: Vec<AssemblyMate>,
    /// Physical & electrical connections joining ports across boards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<AssemblyConnection>,
    /// Explicit cross-board Net Ties / Net Bridges for intentional differing net
    /// names or galvanic domain joins across boards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_bridges: Vec<NetBridge>,
    /// Minimum 3D mechanical clearance between non-mated boards/bodies in nm
    /// (defaults to 0.50 mm when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_clearance_nm: Option<Nm>,
    /// Optional defaults for combining this assembly's boards onto one shared
    /// mixed-board fabrication panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_defaults: Option<AssemblyPanelDefaults>,
}

fn default_assembly_format() -> String {
    ASSEMBLY_FORMAT.to_owned()
}

fn default_assembly_version() -> u32 {
    ASSEMBLY_FORMAT_VERSION
}

impl AssemblySpec {
    /// Create a new v1 assembly manifest with canonical envelope headers.
    pub fn new(name: impl Into<String>, boards: Vec<BoardEntry>) -> Self {
        Self {
            format: ASSEMBLY_FORMAT.to_owned(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: name.into(),
            description: None,
            boards,
            linked_mechanicals: Vec::new(),
            mates: Vec::new(),
            connections: Vec::new(),
            net_bridges: Vec::new(),
            min_clearance_nm: None,
            panel_defaults: None,
        }
    }

    /// Structural validation of envelope, ids, slugs, bounds, references, and positive dimensions.
    pub fn validate(&self) -> Result<(), String> {
        if self.format != ASSEMBLY_FORMAT {
            return Err(format!(
                "assembly: unsupported format '{}' (expected '{ASSEMBLY_FORMAT}')",
                self.format
            ));
        }
        if self.version != ASSEMBLY_FORMAT_VERSION {
            return Err(format!(
                "assembly: unsupported format version {} (expected {ASSEMBLY_FORMAT_VERSION})",
                self.version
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
            if b.id.trim().is_empty() {
                return Err("assembly: field 'board.id' must not be whitespace-only".into());
            }
            if !board_ids.insert(b.id.as_str()) {
                return Err(format!("assembly: duplicate board id '{}'", b.id));
            }
            if b.board_id.is_none() && b.project_path.is_none() {
                return Err(format!(
                    "assembly: board '{}' must specify at least one of 'board_id' (in-container) or 'project_path' (external)",
                    b.id
                ));
            }
            if let Some(slug) = &b.board_id {
                validate_board_slug(slug)
                    .map_err(|e| format!("assembly: board '{}' has invalid board_id: {e}", b.id))?;
            }
            if let Some(path) = &b.project_path {
                check_text("board.project_path", path, true)?;
                if path.trim().is_empty() {
                    return Err(format!(
                        "assembly: board '{}' project_path must not be whitespace-only",
                        b.id
                    ));
                }
            }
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
            if b.bend_angle_overrides_mdeg.len() > MAX_FLEX_ZONES {
                return Err(format!(
                    "assembly: board '{}' exceeds {MAX_FLEX_ZONES} bend_angle_overrides_mdeg",
                    b.id
                ));
            }
            b.substrate.validate(&b.id)?;
        }

        if self.linked_mechanicals.len() > MAX_LINKED_MECHANICALS {
            return Err(format!(
                "assembly: at most {MAX_LINKED_MECHANICALS} linked_mechanicals allowed"
            ));
        }
        let mut mech_ids = BTreeSet::new();
        for lm in &self.linked_mechanicals {
            check_text("linked_mechanical.id", &lm.id, true)?;
            if lm.id.trim().is_empty() {
                return Err(
                    "assembly: field 'linked_mechanical.id' must not be whitespace-only".into(),
                );
            }
            if !mech_ids.insert(lm.id.as_str()) {
                return Err(format!(
                    "assembly: duplicate linked_mechanical id '{}'",
                    lm.id
                ));
            }
            if lm.mechanical_id.is_none() && lm.design_path.is_none() {
                return Err(format!(
                    "assembly: linked_mechanical '{}' must specify at least one of 'mechanical_id' (in-container) or 'design_path' (external)",
                    lm.id
                ));
            }
            if let Some(mid) = &lm.mechanical_id {
                validate_board_slug(mid).map_err(|e| {
                    format!(
                        "assembly: linked_mechanical '{}' has invalid mechanical_id: {e}",
                        lm.id
                    )
                })?;
            }
            if let Some(path) = &lm.design_path {
                check_text("linked_mechanical.design_path", path, true)?;
                if path.trim().is_empty() {
                    return Err(
                        "assembly: field 'linked_mechanical.design_path' must not be whitespace-only"
                            .into(),
                    );
                }
            }
            if let Some(name) = &lm.name {
                check_text("linked_mechanical.name", name, false)?;
            }
            if let Some(opacity) = lm.default_opacity
                && opacity > 100
            {
                return Err(format!(
                    "assembly: linked_mechanical '{}' default_opacity {} must be in 0–100",
                    lm.id, opacity
                ));
            }
            if let Some([lo, hi]) = lm.inner_bounds_nm
                && (0..3).any(|k| lo[k].get() > hi[k].get())
            {
                return Err(format!(
                    "assembly: linked_mechanical '{}' inner_bounds_nm min exceeds max",
                    lm.id
                ));
            }
        }

        if self.mates.len() > MAX_ASSEMBLY_MATES {
            return Err(format!(
                "assembly: at most {MAX_ASSEMBLY_MATES} mates allowed"
            ));
        }
        let mut mate_ids = BTreeSet::new();
        for m in &self.mates {
            check_text("mate.id", &m.id, true)?;
            if !mate_ids.insert(m.id.as_str()) {
                return Err(format!("assembly: duplicate mate id '{}'", m.id));
            }
            m.port_a.validate("mate.port_a", &board_ids, &mech_ids)?;
            m.port_b.validate("mate.port_b", &board_ids, &mech_ids)?;
            if m.port_a.body_key() == m.port_b.body_key() {
                return Err(format!(
                    "assembly: mate '{}' cannot mate body '{}' to itself",
                    m.id,
                    m.port_a.body_key().0
                ));
            }
            if let MateKind::Slider {
                min_nm: Some(lo),
                max_nm: Some(hi),
            } = m.kind
                && lo.get() > hi.get()
            {
                return Err(format!(
                    "assembly: mate '{}' slider min_nm exceeds max_nm",
                    m.id
                ));
            }
        }

        if self.connections.len() > MAX_ASSEMBLY_CONNECTIONS {
            return Err(format!(
                "assembly: at most {MAX_ASSEMBLY_CONNECTIONS} connections allowed"
            ));
        }
        let mut conn_ids = BTreeSet::new();
        for conn in &self.connections {
            let id = conn.id();
            check_text("connection.id", id, true)?;
            if !conn_ids.insert(id) {
                return Err(format!("assembly: duplicate connection id '{id}'"));
            }
            conn.validate(&board_ids, &mech_ids)?;
        }

        if self.net_bridges.len() > MAX_NET_BRIDGES {
            return Err(format!(
                "assembly: at most {MAX_NET_BRIDGES} net_bridges allowed"
            ));
        }
        let mut bridge_ids = BTreeSet::new();
        for br in &self.net_bridges {
            check_text("net_bridge.id", &br.id, true)?;
            if !bridge_ids.insert(br.id.as_str()) {
                return Err(format!("assembly: duplicate net_bridge id '{}'", br.id));
            }
            if let Some(cid) = &br.connection_id {
                check_text("net_bridge.connection_id", cid, true)?;
                if !conn_ids.contains(cid.as_str()) {
                    return Err(format!(
                        "assembly: net_bridge '{}' references unknown connection '{}'",
                        br.id, cid
                    ));
                }
            }
            check_board_ref("net_bridge.board_a", &br.board_a, &board_ids)?;
            check_board_ref("net_bridge.board_b", &br.board_b, &board_ids)?;
            check_text("net_bridge.net_a", &br.net_a, true)?;
            check_text("net_bridge.net_b", &br.net_b, true)?;
            if let Some(note) = &br.note {
                check_text("net_bridge.note", note, false)?;
            }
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

    /// Look up a linked mechanical reference by id.
    pub fn linked_mechanical(&self, id: &str) -> Option<&LinkedMechanicalRef> {
        self.linked_mechanicals.iter().find(|m| m.id == id)
    }

    /// Look up a mate by id.
    pub fn mate(&self, id: &str) -> Option<&AssemblyMate> {
        self.mates.iter().find(|m| m.id == id)
    }

    /// Look up a connection by id.
    pub fn connection(&self, id: &str) -> Option<&AssemblyConnection> {
        self.connections.iter().find(|c| c.id() == id)
    }

    /// Look up a net bridge by id.
    pub fn net_bridge(&self, id: &str) -> Option<&NetBridge> {
        self.net_bridges.iter().find(|b| b.id == id)
    }

    /// Allocate the lowest unused positive integer mate ID (`"{prefix}1"`, `"{prefix}2"`, ...).
    pub fn next_mate_id(&self, prefix: &str) -> String {
        next_unused_id(prefix, self.mates.iter().map(|m| m.id.as_str()))
    }

    /// Allocate the lowest unused positive integer connection ID (`"{prefix}1"`, `"{prefix}2"`, ...).
    pub fn next_connection_id(&self, prefix: &str) -> String {
        next_unused_id(prefix, self.connections.iter().map(AssemblyConnection::id))
    }

    /// Allocate the lowest unused positive integer net bridge ID (`"{prefix}1"`, `"{prefix}2"`, ...).
    pub fn next_bridge_id(&self, prefix: &str) -> String {
        next_unused_id(prefix, self.net_bridges.iter().map(|b| b.id.as_str()))
    }

    /// Allocate the lowest unused positive integer ID (`"{prefix}1"`, `"{prefix}2"`, ...)
    /// across mates, connections, and net bridges.
    pub fn next_id(&self, prefix: &str) -> String {
        next_unused_id(
            prefix,
            self.mates
                .iter()
                .map(|m| m.id.as_str())
                .chain(self.connections.iter().map(AssemblyConnection::id))
                .chain(self.net_bridges.iter().map(|b| b.id.as_str())),
        )
    }
}

fn next_unused_id<'a>(prefix: &str, existing: impl IntoIterator<Item = &'a str>) -> String {
    let used: BTreeSet<&'a str> = existing.into_iter().collect();
    let mut n = 1usize;
    loop {
        let candidate = format!("{prefix}{n}");
        if !used.contains(candidate.as_str()) {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

/// Rigid 3D pose in assembly coordinates: translation in integer nm and
/// intrinsic X → Y → Z Euler angles in integer millidegrees.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct TransformSpec {
    #[serde(default, skip_serializing_if = "is_zero_nm3")]
    pub origin_nm: [Nm; 3],
    #[serde(default, skip_serializing_if = "is_zero_angle3")]
    pub rotation_mdeg: [Angle; 3],
}

impl TransformSpec {
    pub const IDENTITY: Self = Self {
        origin_nm: [Nm::ZERO; 3],
        rotation_mdeg: [Angle::ZERO; 3],
    };

    pub const fn identity() -> Self {
        Self::IDENTITY
    }

    pub fn new(origin_nm: [Nm; 3], rotation_mdeg: [Angle; 3]) -> Self {
        Self {
            origin_nm,
            rotation_mdeg,
        }
    }

    pub fn is_identity(&self) -> bool {
        is_zero_nm3(&self.origin_nm) && is_zero_angle3(&self.rotation_mdeg)
    }

    pub fn to_transform3(&self) -> Transform3 {
        let t = [
            self.origin_nm[0].to_mm_f64(),
            self.origin_nm[1].to_mm_f64(),
            self.origin_nm[2].to_mm_f64(),
        ];
        let r = [
            self.rotation_mdeg[0].to_degrees_f64(),
            self.rotation_mdeg[1].to_degrees_f64(),
            self.rotation_mdeg[2].to_degrees_f64(),
        ];
        Transform3::translation(t).then(&Transform3::intrinsic_xyz(r))
    }

    pub fn to_mm_deg(&self) -> [f64; 6] {
        [
            self.origin_nm[0].to_mm_f64(),
            self.origin_nm[1].to_mm_f64(),
            self.origin_nm[2].to_mm_f64(),
            self.rotation_mdeg[0].to_degrees_f64(),
            self.rotation_mdeg[1].to_degrees_f64(),
            self.rotation_mdeg[2].to_degrees_f64(),
        ]
    }

    /// Construct a [`TransformSpec`] whose origin is `origin_mm` and whose local
    /// `+Z` axis aligns with `z_axis` (with optional `+X` reference `x_axis`),
    /// rounded to integer nanometres and millidegrees.
    pub fn from_frame(origin_mm: [f64; 3], z_axis: [f64; 3], x_axis: Option<[f64; 3]>) -> Self {
        let norm = |v: [f64; 3], fallback: [f64; 3]| -> [f64; 3] {
            let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            if l.is_finite() && l > 1e-12 {
                [v[0] / l, v[1] / l, v[2] / l]
            } else {
                fallback
            }
        };
        let cross = |a: [f64; 3], b: [f64; 3]| -> [f64; 3] {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        };
        let dot = |a: [f64; 3], b: [f64; 3]| -> f64 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] };

        let z = norm(z_axis, [0.0, 0.0, 1.0]);
        let fallback_x = if z[2].abs() < 0.9 {
            norm(cross([0.0, 0.0, 1.0], z), [1.0, 0.0, 0.0])
        } else {
            [1.0, 0.0, 0.0]
        };
        let x = x_axis
            .map(|rx| {
                let d = dot(rx, z);
                norm(
                    [rx[0] - z[0] * d, rx[1] - z[1] * d, rx[2] - z[2] * d],
                    fallback_x,
                )
            })
            .unwrap_or(fallback_x);
        let y = norm(cross(z, x), [0.0, 1.0, 0.0]);
        // Column-basis rotation matrix R = [x | y | z] stored row-major.
        let rotation = [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]];
        let deg = sparksmith_core::library::package_fit::intrinsic_xyz_of(&rotation);
        let origin_nm = [
            Nm::from_mm_f64_rounded(origin_mm[0]).unwrap_or_default(),
            Nm::from_mm_f64_rounded(origin_mm[1]).unwrap_or_default(),
            Nm::from_mm_f64_rounded(origin_mm[2]).unwrap_or_default(),
        ];
        let rotation_mdeg = [
            Angle::from_degrees_f64_rounded(deg[0]).unwrap_or_default(),
            Angle::from_degrees_f64_rounded(deg[1]).unwrap_or_default(),
            Angle::from_degrees_f64_rounded(deg[2]).unwrap_or_default(),
        ];
        Self {
            origin_nm,
            rotation_mdeg,
        }
    }
}

/// Uniform reference to any [`sparksmith_core::library::port::MatingPort`] in the assembly.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PortRef {
    /// A component's MatingPort on a board (e.g. `main:J4:ffc_slot`, `main:H1:top_mount`).
    Component {
        board: String,
        designator: String,
        port: String,
    },
    /// A PCB board feature (e.g. `SolvedMountingHole` on Top or Bottom face).
    BoardHole {
        board: String,
        feature_id: BoardFeatureId,
        face: Layer,
    },
    /// A SolidCraft `LinkedMechanicalRef` `NamedOrigin` / interface port.
    Mechanical { mechanical: String, port: String },
    /// A body-local planar frame picked on any board face/edge or rendered
    /// SolidCraft `.sc` enclosure wall (driving mates without pre-authored
    /// `NamedOrigin`s).
    FaceFrame {
        /// Owning rigid body id (`BoardEntry::id` when `!mechanical`, or
        /// `LinkedMechanicalRef::id` when `mechanical`).
        body: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mechanical: bool,
        frame: TransformSpec,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        face_name: Option<String>,
    },
}

impl PortRef {
    pub fn component(
        board: impl Into<String>,
        designator: impl Into<String>,
        port: impl Into<String>,
    ) -> Self {
        Self::Component {
            board: board.into(),
            designator: designator.into(),
            port: port.into(),
        }
    }

    pub fn board_hole(board: impl Into<String>, feature_id: BoardFeatureId, face: Layer) -> Self {
        Self::BoardHole {
            board: board.into(),
            feature_id,
            face,
        }
    }

    pub fn mechanical(mechanical: impl Into<String>, port: impl Into<String>) -> Self {
        Self::Mechanical {
            mechanical: mechanical.into(),
            port: port.into(),
        }
    }

    pub fn face_frame(
        body: impl Into<String>,
        mechanical: bool,
        frame: TransformSpec,
        body_name: Option<String>,
        face_name: Option<String>,
    ) -> Self {
        Self::FaceFrame {
            body: body.into(),
            mechanical,
            frame,
            body_name,
            face_name,
        }
    }

    /// Board id if this port lives on a PCB (`Component`, `BoardHole`, or board `FaceFrame`).
    pub fn board_id(&self) -> Option<&str> {
        match self {
            Self::Component { board, .. } | Self::BoardHole { board, .. } => Some(board.as_str()),
            Self::FaceFrame {
                body,
                mechanical: false,
                ..
            } => Some(body.as_str()),
            Self::Mechanical { .. }
            | Self::FaceFrame {
                mechanical: true, ..
            } => None,
        }
    }

    /// Component designator if this is a [`PortRef::Component`].
    pub fn designator(&self) -> Option<&str> {
        match self {
            Self::Component { designator, .. } => Some(designator.as_str()),
            Self::BoardHole { .. } | Self::Mechanical { .. } | Self::FaceFrame { .. } => None,
        }
    }

    /// Mechanical id if this port lives on a `LinkedMechanicalRef`.
    pub fn mechanical_id(&self) -> Option<&str> {
        match self {
            Self::Mechanical { mechanical, .. } => Some(mechanical.as_str()),
            Self::FaceFrame {
                body,
                mechanical: true,
                ..
            } => Some(body.as_str()),
            Self::Component { .. }
            | Self::BoardHole { .. }
            | Self::FaceFrame {
                mechanical: false, ..
            } => None,
        }
    }

    /// Canonical `(body_id, is_mechanical)` key identifying the rigid body owning this port.
    pub fn body_key(&self) -> (&str, bool) {
        match self {
            Self::Component { board, .. } | Self::BoardHole { board, .. } => {
                (board.as_str(), false)
            }
            Self::Mechanical { mechanical, .. } => (mechanical.as_str(), true),
            Self::FaceFrame {
                body, mechanical, ..
            } => (body.as_str(), *mechanical),
        }
    }

    /// Human-readable label (e.g. `main:J4:ffc_slot`, `ui:hole_1:bottom`, `case:boss_1`).
    pub fn display_label(&self) -> String {
        match self {
            Self::Component {
                board,
                designator,
                port,
            } => format!("{board}:{designator}:{port}"),
            Self::BoardHole {
                board,
                feature_id,
                face,
            } => {
                let face_s = match face {
                    Layer::Top => "top",
                    Layer::Bottom => "bottom",
                };
                format!("{board}:hole_{}:{face_s}", feature_id.0)
            }
            Self::Mechanical { mechanical, port } => format!("{mechanical}:{port}"),
            Self::FaceFrame {
                body,
                body_name,
                face_name,
                ..
            } => match (body_name.as_deref(), face_name.as_deref()) {
                (Some(bn), Some(fn_)) if !bn.is_empty() && !fn_.is_empty() => {
                    format!("{body}:{bn}:{fn_}")
                }
                (_, Some(fn_)) if !fn_.is_empty() => format!("{body}:{fn_}"),
                (Some(bn), _) if !bn.is_empty() => format!("{body}:{bn}"),
                _ => format!("{body}:face"),
            },
        }
    }

    fn validate(
        &self,
        field: &str,
        board_ids: &BTreeSet<&str>,
        mech_ids: &BTreeSet<&str>,
    ) -> Result<(), String> {
        match self {
            Self::Component {
                board,
                designator,
                port,
            } => {
                check_board_ref(field, board, board_ids)?;
                check_text("port_ref.designator", designator, true)?;
                check_text("port_ref.port", port, true)?;
            }
            Self::BoardHole { board, .. } => {
                check_board_ref(field, board, board_ids)?;
            }
            Self::Mechanical { mechanical, port } => {
                if !mech_ids.contains(mechanical.as_str()) {
                    return Err(format!(
                        "assembly: '{field}' references unknown linked_mechanical '{mechanical}'"
                    ));
                }
                check_text("port_ref.port", port, true)?;
            }
            Self::FaceFrame {
                body,
                mechanical,
                body_name,
                face_name,
                ..
            } => {
                if *mechanical {
                    if !mech_ids.contains(body.as_str()) {
                        return Err(format!(
                            "assembly: '{field}' references unknown linked_mechanical '{body}'"
                        ));
                    }
                } else {
                    check_board_ref(field, body, board_ids)?;
                }
                if let Some(bn) = body_name {
                    check_text("port_ref.body_name", bn, false)?;
                }
                if let Some(fn_) = face_name {
                    check_text("port_ref.face_name", fn_, false)?;
                }
            }
        }
        Ok(())
    }
}

/// Kinematic degree-of-freedom kind of an [`AssemblyMate`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MateKind {
    /// Zero relative degrees of freedom: frames seat face-to-face at `clocking_mdeg` + `offset_nm`.
    #[default]
    Rigid,
    /// Coaxial alignment along `mating_axis`: revolute (1 DOF spin) when seated on a standoff
    /// shoulder, or cylindrical (2 DOF spin + slide) for unseated holes/pins.
    Coaxial,
    /// Coplanar flush contact (`mating_axis` opposite, 3 DOF planar slide + spin).
    PlanarFlush,
    /// Prismatic slider along `mating_axis` with optional travel limits in nm.
    Slider {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_nm: Option<Nm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_nm: Option<Nm>,
    },
}

/// First-class mechanical mate between ANY two compatible ports (B2B, standoff↔hole,
/// board↔enclosure boss, right-angle header, etc.). Multiple mates between the same
/// pair of bodies are natively supported and solved as a closed kinematic loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyMate {
    pub id: String,
    pub port_a: PortRef,
    pub port_b: PortRef,
    #[serde(default)]
    pub kind: MateKind,
    /// Discrete clocking rotation about `mating_axis` (validated against `Keying` of both ports).
    #[serde(default, skip_serializing_if = "is_zero_angle")]
    pub clocking_mdeg: Angle,
    /// Optional additional axial offset along port A's `+mating_axis` (0 = exact seated engagement).
    #[serde(default, skip_serializing_if = "is_zero_nm")]
    pub offset_nm: Nm,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suppressed: bool,
}

/// One child board in a multi-board assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardEntry {
    /// Stable board identifier within this assembly (e.g. `"mainboard"`, `"daughterboard"`, `"ui"`).
    pub id: String,
    /// Optional human-readable title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Short designator prefix used in unified BOM and mixed panelization
    /// (defaults to `id`, e.g. `"B1"` -> `"B1:U1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Sibling board slug inside the enclosing unified `.sparksmith` container
    /// (`boards/<board_id>/`, matching `[a-z0-9][a-z0-9_-]{0,63}`).
    /// At least one of `board_id` or `project_path` must be specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    /// Path to an external `.sparksmith` project file (relative to the assembly
    /// file or absolute). At least one of `board_id` or `project_path` must be
    /// specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    /// Grounded boards are held fixed at [`Self::initial_pose`]; ungrounded boards
    /// are positioned by [`AssemblySpec::mates`] (starting from `initial_pose` as seed).
    #[serde(default)]
    pub grounded: bool,
    /// Exact pose when `grounded == true`, or initial seed pose for the kinematic
    /// solver when positioned by mates (or unmated free pose).
    #[serde(default, skip_serializing_if = "TransformSpec::is_identity")]
    pub initial_pose: TransformSpec,
    /// Optional PCB laminate thickness override in nm (defaults to the child
    /// project's stackup thickness).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thickness_override_nm: Option<Nm>,
    /// Substrate construction: standard rigid PCB, all-flex (FPC) circuit, or
    /// rigid-flex circuit with parametric 3D bend regions and stiffener zones.
    #[serde(default, skip_serializing_if = "BoardSubstrate::is_rigid")]
    pub substrate: BoardSubstrate,
    /// Optional per-configuration fold-angle overrides keyed by canonical
    /// `BendLine::id` defined in the child board's `board.json`
    /// (`Stackup::bend_lines`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bend_angle_overrides_mdeg: BTreeMap<u32, SignedAngle>,
}

/// Distinguished source location of a child [`BoardEntry`]: either a sibling
/// board inside the enclosing unified `.sparksmith` container (`boards/<slug>/`)
/// or an external `.sparksmith` project file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardSourceRef<'a> {
    /// Sibling board inside the enclosing `.sparksmith` container (`boards/<board_id>/`).
    ContainerBoard { board_id: &'a str },
    /// External `.sparksmith` project file (optionally naming a specific `board_id` slug inside it).
    ExternalProject {
        project_path: &'a str,
        board_id: Option<&'a str>,
    },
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
    let mut bend_line_ids = BTreeSet::new();
    for b in bend_regions {
        check_text("bend_region.id", &b.id, true)?;
        if !bend_ids.insert(b.id.as_str()) {
            return Err(format!(
                "assembly: board '{board_id}' has duplicate bend_region id '{}'",
                b.id
            ));
        }
        if let Some(bl_id) = b.bend_line_id
            && !bend_line_ids.insert(bl_id)
        {
            return Err(format!(
                "assembly: board '{board_id}' has duplicate bend_line_id {bl_id}"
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
    /// Optional canonical `BendLine::id` defined in the child board's `board.json`
    /// (`Stackup::bend_lines`) that this assembly bend region binds to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bend_line_id: Option<u32>,
    /// Point on the in-plane bend line in board local coordinates (nm).
    pub axis_origin_nm: [Nm; 2],
    /// Direction of the in-plane bend line in the board XY plane (millidegrees).
    pub axis_dir_mdeg: Angle,
    /// Cylindrical neutral-axis bend radius (nm).
    pub bend_radius_nm: Nm,
    /// Signed bend angle in millidegrees (`-360_000..=360_000`; positive bends
    /// toward `+Z`, negative bends toward `-Z`).
    pub bend_angle_mdeg: SignedAngle,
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

    /// Resolve whether this entry references a container-local sibling board
    /// (`boards/<board_id>/`) or an external `.sparksmith` project.
    pub fn source_ref(&self) -> Option<BoardSourceRef<'_>> {
        if let Some(project_path) = self.project_path.as_deref() {
            Some(BoardSourceRef::ExternalProject {
                project_path,
                board_id: self.board_id.as_deref(),
            })
        } else {
            self.board_id
                .as_deref()
                .map(|board_id| BoardSourceRef::ContainerBoard { board_id })
        }
    }

    /// `true` when this board is a container-local sibling (`board_id` set, no external `project_path`).
    pub fn is_in_container(&self) -> bool {
        self.board_id.is_some() && self.project_path.is_none()
    }

    /// `true` when this board points to an external `.sparksmith` project file.
    pub fn is_external(&self) -> bool {
        self.project_path.is_some()
    }

    /// Relative directory inside a unified `.sparksmith` container (`boards/<board_id>`),
    /// when `board_id` is set.
    pub fn container_board_dir(&self) -> Option<String> {
        self.board_id
            .as_deref()
            .map(|slug| format!("boards/{slug}"))
    }

    /// Human-readable display label of the board's source path or container board directory.
    pub fn source_display(&self) -> String {
        match self.source_ref() {
            Some(BoardSourceRef::ContainerBoard { board_id }) => format!("boards/{board_id}"),
            Some(BoardSourceRef::ExternalProject {
                project_path,
                board_id: Some(board_id),
            }) => format!("{project_path}#boards/{board_id}"),
            Some(BoardSourceRef::ExternalProject {
                project_path,
                board_id: None,
            }) => project_path.to_owned(),
            None => self.id.clone(),
        }
    }
}

/// Reference to a linked mechanical 3D design (`.sc`, `.solidcraft`, `.step`, or `.glb`)
/// participating in the assembly, with optional rigid placement, default opacity,
/// and inner keep-in envelope bounds for mechanical clearance checking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkedMechanicalRef {
    /// Unique identifier across `linked_mechanicals`, matching glTF node `mech__<id>`.
    pub id: String,
    /// In-container mechanical design slug inside the enclosing `.sparksmith`
    /// container (`mechanical/<mechanical_id>.sc`, matching `[a-z0-9][a-z0-9_-]{0,63}`).
    /// At least one of `mechanical_id` or `design_path` must be specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanical_id: Option<String>,
    /// Path to an external mechanical design file (relative to the assembly file
    /// or absolute). At least one of `mechanical_id` or `design_path` must be
    /// specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_path: Option<String>,
    /// Optional human-readable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether this mechanical part is grounded at [`Self::initial_pose`].
    #[serde(default)]
    pub grounded: bool,
    /// Rigid 3D pose (exact when grounded, or initial solver seed when mated).
    #[serde(default, skip_serializing_if = "TransformSpec::is_identity")]
    pub initial_pose: TransformSpec,
    /// Optional default PBR opacity percentage in `0..=100` (defaults to 100% opaque).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_opacity: Option<u8>,
    /// Optional inner keep-in volume `[min, max]` in assembly nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_bounds_nm: Option<[[Nm; 3]; 2]>,
}

/// Distinguished source location of a [`LinkedMechanicalRef`]: either an asset
/// stored inside the enclosing `.sparksmith` container (`mechanical/`) or an
/// external CAD file path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MechanicalSourceRef<'a> {
    /// Mechanical design inside the enclosing `.sparksmith` container (`mechanical/<mechanical_id>.sc`).
    ContainerMechanical { mechanical_id: &'a str },
    /// External mechanical design file (optionally paired with a container `mechanical_id`).
    ExternalFile {
        design_path: &'a str,
        mechanical_id: Option<&'a str>,
    },
}

fn is_zero_nm(n: &Nm) -> bool {
    *n == Nm::ZERO
}

fn is_zero_angle(a: &Angle) -> bool {
    *a == Angle::ZERO
}

fn is_zero_nm3(v: &[Nm; 3]) -> bool {
    v.iter().all(|n| *n == Nm::ZERO)
}

fn is_zero_angle3(v: &[Angle; 3]) -> bool {
    v.iter().all(|a| *a == Angle::ZERO)
}

impl LinkedMechanicalRef {
    /// Create a minimal external mechanical reference with identity transform and default opaque visibility.
    pub fn new(id: impl Into<String>, design_path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            mechanical_id: None,
            design_path: Some(design_path.into()),
            name: None,
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            default_opacity: None,
            inner_bounds_nm: None,
        }
    }

    /// Create a minimal in-container mechanical reference (`mechanical/<mechanical_id>.sc`)
    /// with identity transform and default opaque visibility.
    pub fn in_container(id: impl Into<String>, mechanical_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            mechanical_id: Some(mechanical_id.into()),
            design_path: None,
            name: None,
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            default_opacity: None,
            inner_bounds_nm: None,
        }
    }

    /// Resolve whether this mechanical reference is container-local or external.
    pub fn source_ref(&self) -> Option<MechanicalSourceRef<'_>> {
        if let Some(design_path) = self.design_path.as_deref() {
            Some(MechanicalSourceRef::ExternalFile {
                design_path,
                mechanical_id: self.mechanical_id.as_deref(),
            })
        } else {
            self.mechanical_id
                .as_deref()
                .map(|mechanical_id| MechanicalSourceRef::ContainerMechanical { mechanical_id })
        }
    }

    /// `true` when this reference targets an in-container `mechanical/<mechanical_id>.sc` design.
    pub fn is_in_container(&self) -> bool {
        self.mechanical_id.is_some() && self.design_path.is_none()
    }

    /// `true` when this reference targets an external mechanical file path.
    pub fn is_external(&self) -> bool {
        self.design_path.is_some()
    }

    /// Default relative path inside the enclosing `.sparksmith` container
    /// (`mechanical/<mechanical_id>.sc`) when `mechanical_id` is set.
    pub fn container_mechanical_path(&self) -> Option<String> {
        self.mechanical_id
            .as_deref()
            .map(|mid| format!("mechanical/{mid}.sc"))
    }

    /// Canonical source path/key used for BOM grouping and display.
    pub fn source_key(&self) -> String {
        if let Some(path) = self.design_path.as_deref() {
            path.to_owned()
        } else if let Some(mid) = self.mechanical_id.as_deref() {
            format!("mechanical/{mid}.sc")
        } else {
            self.id.clone()
        }
    }

    /// Human-readable display label: `name` if set and non-empty, otherwise `id`.
    pub fn display_label(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(self.id.as_str())
    }

    /// Canonical glTF 2.0 top-level node key (`mech__<id>`).
    pub fn gltf_node_key(&self) -> String {
        format!("mech__{}", self.id)
    }

    /// Default PBR opacity in `0.0..=1.0` (defaults to `1.0` when omitted).
    pub fn default_opacity_f32(&self) -> f32 {
        let pct = self.default_opacity.unwrap_or(100).min(100);
        f32::from(pct) / 100.0
    }

    /// Rigid transform `[tx, ty, tz, rx, ry, rz]` in millimetres and degrees.
    pub fn transform_mm_deg(&self) -> [f64; 6] {
        self.initial_pose.to_mm_deg()
    }
}

/// Optional per-board panelization defaults for exporting an assembly's boards
/// onto one shared mixed-board fabrication panel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyPanelDefaults {
    /// Copies of each board per panel (`board_id -> count`, defaults to 1).
    #[serde(default)]
    pub counts: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_x_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_y_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_width_nm: Option<Nm>,
}

/// Pin-mapping mode for a [`AssemblyConnection::DirectMate`] connector pair.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", content = "pairs", rename_all = "snake_case")]
pub enum PinMapMode {
    /// Automatically pair geometrically coincident 3D port contacts (within 0.15 mm)
    /// after applying solved assembly transforms.
    #[default]
    AutoFromGeometry,
    /// Pin 1 ↔ Pin 1, Pin 2 ↔ Pin 2, …
    OneToOne,
    /// Pin 1 ↔ Pin N, Pin 2 ↔ Pin N-1, …
    Reversed,
    /// Explicit `(pin_a, pin_b)` pin-number/designation pairs.
    Explicit(Vec<(String, String)>),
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

/// Physical conductor construction for a wire/cable inside a [`AssemblyConnection::CableHarness`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConductorKind {
    #[default]
    DiscreteWire,
    TwistedPair,
    CoaxialShielded,
}

/// One individual conductor inside an [`AssemblyConnection::CableHarness`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessWire {
    pub wire_id: String,
    pub from_port: PortRef,
    pub from_pin: String,
    pub to_port: PortRef,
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

/// Generalized physical + electrical connection between ports in an assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssemblyConnection {
    /// Directly mated electrical ports (B2B header↔socket, mezzanine, card-edge, pogo).
    /// Real 3D connector models mate directly via their `MatingPort` frames.
    DirectMate {
        id: String,
        port_a: PortRef,
        port_b: PortRef,
        #[serde(default)]
        pin_map: PinMapMode,
        #[serde(default)]
        isolated: bool,
    },
    /// Flat flex cable (FFC/FPC) routed between two `PortInterface::FfcFpc` ports.
    /// Contact sides, pitch, and position count are derived directly from the referenced ports.
    FlexInterconnect {
        id: String,
        port_a: PortRef,
        port_b: PortRef,
        cable_type: FfcCableType,
        /// Ribbon thickness in nm (typical 0.30 mm = 300_000 nm).
        #[serde(default = "default_ffc_thickness")]
        thickness_nm: Nm,
        /// Manufacturer minimum bend radius in nm (typical 2.0 mm).
        min_bend_radius_nm: Nm,
        /// Ordered / nominal ribbon length in nm (checked against geometric minimum).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nominal_length_nm: Option<Nm>,
        /// Extra insertion + service slack added to minimum required length (default 8 mm).
        #[serde(default = "default_ffc_slack")]
        slack_nm: Nm,
        /// Optional user 3D waypoints in assembly coordinates; obstacle-aware auto-routing
        /// is used when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        waypoints_nm: Vec<[Nm; 3]>,
        /// Optional manufacturer part number for BOM roll-up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part_number: Option<String>,
        /// Flag an unintended `pin 1 <-> pin N` reversal as an ERC error (defaults to `true`).
        #[serde(default = "default_true")]
        expect_pin1_to_pin1: bool,
        #[serde(default)]
        isolated: bool,
    },
    /// Multi-conductor point-to-point cable / wire harness connecting arbitrary port contacts.
    CableHarness {
        id: String,
        name: String,
        wires: Vec<HarnessWire>,
        /// Shared trunk 3D waypoints in assembly coordinates (nm).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        waypoints_nm: Vec<[Nm; 3]>,
        /// Extra strip/crimp/service allowance per wire in nm (defaults to 10 mm).
        #[serde(default = "default_termination_allowance")]
        extra_termination_length_nm: Nm,
        /// Optional outer protective sleeve / jacket specification (e.g. `"PET Braided 4mm"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sleeve: Option<String>,
        #[serde(default)]
        isolated: bool,
    },
}

impl AssemblyConnection {
    pub fn id(&self) -> &str {
        match self {
            Self::DirectMate { id, .. }
            | Self::FlexInterconnect { id, .. }
            | Self::CableHarness { id, .. } => id.as_str(),
        }
    }

    pub fn is_isolated(&self) -> bool {
        match self {
            Self::DirectMate { isolated, .. }
            | Self::FlexInterconnect { isolated, .. }
            | Self::CableHarness { isolated, .. } => *isolated,
        }
    }

    /// Whether this connection references `board_id` on any endpoint.
    pub fn references_board(&self, board_id: &str) -> bool {
        match self {
            Self::DirectMate { port_a, port_b, .. }
            | Self::FlexInterconnect { port_a, port_b, .. } => {
                port_a.board_id() == Some(board_id) || port_b.board_id() == Some(board_id)
            }
            Self::CableHarness { wires, .. } => wires.iter().any(|w| {
                w.from_port.board_id() == Some(board_id) || w.to_port.board_id() == Some(board_id)
            }),
        }
    }

    fn validate(
        &self,
        board_ids: &BTreeSet<&str>,
        mech_ids: &BTreeSet<&str>,
    ) -> Result<(), String> {
        match self {
            Self::DirectMate {
                id,
                port_a,
                port_b,
                pin_map,
                ..
            } => {
                port_a.validate("direct_mate.port_a", board_ids, mech_ids)?;
                port_b.validate("direct_mate.port_b", board_ids, mech_ids)?;
                if let PinMapMode::Explicit(pairs) = pin_map
                    && pairs.is_empty()
                {
                    return Err(format!(
                        "assembly: direct_mate '{id}' explicit pin_map cannot be empty"
                    ));
                }
            }
            Self::FlexInterconnect {
                id,
                port_a,
                port_b,
                thickness_nm,
                min_bend_radius_nm,
                nominal_length_nm,
                waypoints_nm,
                part_number,
                ..
            } => {
                port_a.validate("flex_interconnect.port_a", board_ids, mech_ids)?;
                port_b.validate("flex_interconnect.port_b", board_ids, mech_ids)?;
                if thickness_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: flex_interconnect '{id}' thickness_nm must be positive"
                    ));
                }
                if min_bend_radius_nm.get() <= 0 {
                    return Err(format!(
                        "assembly: flex_interconnect '{id}' min_bend_radius_nm must be positive"
                    ));
                }
                if let Some(len) = nominal_length_nm
                    && len.get() <= 0
                {
                    return Err(format!(
                        "assembly: flex_interconnect '{id}' nominal_length_nm must be positive"
                    ));
                }
                if waypoints_nm.len() > MAX_ROUTE_WAYPOINTS {
                    return Err(format!(
                        "assembly: flex_interconnect '{id}' exceeds {MAX_ROUTE_WAYPOINTS} waypoints"
                    ));
                }
                if let Some(mpn) = part_number {
                    check_text("flex_interconnect.part_number", mpn, false)?;
                }
            }
            Self::CableHarness {
                id,
                name,
                wires,
                waypoints_nm,
                sleeve,
                ..
            } => {
                check_text("cable_harness.name", name, true)?;
                if let Some(s) = sleeve {
                    check_text("cable_harness.sleeve", s, false)?;
                }
                if wires.is_empty() || wires.len() > MAX_HARNESS_WIRES {
                    return Err(format!(
                        "assembly: cable_harness '{id}' must contain 1–{MAX_HARNESS_WIRES} wires"
                    ));
                }
                if waypoints_nm.len() > MAX_ROUTE_WAYPOINTS {
                    return Err(format!(
                        "assembly: cable_harness '{id}' exceeds {MAX_ROUTE_WAYPOINTS} waypoints"
                    ));
                }
                let mut wire_ids = BTreeSet::new();
                for w in wires {
                    check_text("wire.wire_id", &w.wire_id, true)?;
                    if !wire_ids.insert(w.wire_id.as_str()) {
                        return Err(format!(
                            "assembly: cable_harness '{id}' has duplicate wire_id '{}'",
                            w.wire_id
                        ));
                    }
                    w.from_port
                        .validate("wire.from_port", board_ids, mech_ids)?;
                    w.to_port.validate("wire.to_port", board_ids, mech_ids)?;
                    check_text("wire.from_pin", &w.from_pin, true)?;
                    check_text("wire.to_pin", &w.to_pin, true)?;
                    if w.awg == 0 || w.awg > 40 {
                        return Err(format!(
                            "assembly: wire '{}' AWG {} out of range (1–40)",
                            w.wire_id, w.awg
                        ));
                    }
                    if let Some(wps) = &w.waypoints_override_nm
                        && wps.len() > MAX_ROUTE_WAYPOINTS
                    {
                        return Err(format!(
                            "assembly: wire '{}' exceeds {MAX_ROUTE_WAYPOINTS} waypoints",
                            w.wire_id
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Engineering purpose of an explicit cross-board [`NetBridge`].
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NetBridgePurpose {
    /// Intentional signal rename across boards (e.g. `SPI1_MOSI` ↔ `LCD_DIN`).
    #[default]
    SignalAlias,
    /// Single-point star-ground join across boards (e.g. `AGND` ↔ `DGND`).
    StarGround,
    /// Kelvin sense join across boards.
    KelvinSense,
    /// Chassis / cable shield bond across boards.
    ShieldBond,
    /// Intentional power-supply domain join across boards (e.g. `VBUS` ↔ `VIN_5V`).
    SupplyJoin,
}

/// First-class cross-board Net Tie / Net Bridge approving differing net names
/// or galvanic domain joins across boards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetBridge {
    pub id: String,
    /// Optional connection id scoping this bridge (`None` = assembly-wide).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub board_a: String,
    pub net_a: String,
    pub board_b: String,
    pub net_b: String,
    #[serde(default)]
    pub purpose: NetBridgePurpose,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl NetBridge {
    /// Whether this bridge covers a connection edge between `(board_x, net_x)` and
    /// `(board_y, net_y)` (in either direction) on `connection_id`.
    pub fn matches_edge(
        &self,
        connection_id: &str,
        board_x: &str,
        net_x: &str,
        board_y: &str,
        net_y: &str,
    ) -> bool {
        if let Some(scoped) = self.connection_id.as_deref()
            && scoped != connection_id
        {
            return false;
        }
        let fwd = self.board_a == board_x
            && self.board_b == board_y
            && self.net_a.eq_ignore_ascii_case(net_x)
            && self.net_b.eq_ignore_ascii_case(net_y);
        let rev = self.board_a == board_y
            && self.board_b == board_x
            && self.net_a.eq_ignore_ascii_case(net_y)
            && self.net_b.eq_ignore_ascii_case(net_x);
        fwd || rev
    }
}

fn default_ffc_thickness() -> Nm {
    Nm::try_new(300_000).unwrap_or(Nm::ZERO)
}

fn default_ffc_slack() -> Nm {
    Nm::try_new(8_000_000).unwrap_or(Nm::ZERO)
}

fn default_termination_allowance() -> Nm {
    Nm::try_new(10_000_000).unwrap_or(Nm::ZERO)
}

fn default_true() -> bool {
    true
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> AssemblySpec {
        AssemblySpec::new(
            "test-asm",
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
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        )
    }

    fn dummy_mate(id: &str) -> AssemblyMate {
        AssemblyMate {
            id: id.into(),
            port_a: PortRef::component("main", "J1", "mating"),
            port_b: PortRef::component("ui", "J1", "mating"),
            kind: MateKind::Rigid,
            clocking_mdeg: Angle::ZERO,
            offset_nm: Nm::ZERO,
            suppressed: false,
        }
    }

    #[test]
    fn next_id_allocates_lowest_unused_after_deletion() {
        let mut spec = sample_spec();
        assert_eq!(spec.next_mate_id("mate_"), "mate_1");

        spec.mates.push(dummy_mate("mate_1"));
        spec.mates.push(dummy_mate("mate_2"));
        assert_eq!(spec.next_mate_id("mate_"), "mate_3");

        // Deleting mate_1 must allocate mate_1 (never colliding with mate_2).
        spec.mates.retain(|m| m.id != "mate_1");
        assert_eq!(spec.next_mate_id("mate_"), "mate_1");

        // Deleting mate_2 from [mate_1, mate_2, mate_3] must allocate mate_2.
        spec.mates.push(dummy_mate("mate_1"));
        spec.mates.push(dummy_mate("mate_3"));
        spec.mates.retain(|m| m.id != "mate_2");
        assert_eq!(spec.next_mate_id("mate_"), "mate_2");

        // Connections & bridges allocate lowest unused per kind.
        spec.connections.push(AssemblyConnection::DirectMate {
            id: "b2b_2".into(),
            port_a: PortRef::component("main", "J1", "mating"),
            port_b: PortRef::component("ui", "J1", "mating"),
            pin_map: PinMapMode::OneToOne,
            isolated: false,
        });
        assert_eq!(spec.next_connection_id("b2b_"), "b2b_1");

        spec.net_bridges.push(NetBridge {
            id: "bridge_2".into(),
            connection_id: None,
            board_a: "main".into(),
            net_a: "A".into(),
            board_b: "ui".into(),
            net_b: "B".into(),
            purpose: NetBridgePurpose::SignalAlias,
            note: None,
        });
        assert_eq!(spec.next_bridge_id("bridge_"), "bridge_1");

        // Cross-collection `next_id` avoids collisions across all three lists.
        spec.mates.push(dummy_mate("item_1"));
        spec.connections.push(AssemblyConnection::DirectMate {
            id: "item_2".into(),
            port_a: PortRef::component("main", "J1", "mating"),
            port_b: PortRef::component("ui", "J1", "mating"),
            pin_map: PinMapMode::OneToOne,
            isolated: false,
        });
        assert_eq!(spec.next_id("item_"), "item_3");
    }
}
