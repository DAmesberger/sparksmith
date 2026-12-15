//! Holistic 3D Assemblies & Mechanical 3D Assets (contract 1.12):
//! pinned PCB revisions, mechanical shell/part assets (`.solidcraft`/`.step`/`.glb`),
//! Studio PBR `assembly.glb` blobs, cross-board ERC, and glTF 2.0 node naming
//! conventions (`pcb__<id>`, `mech__<id>`, `ic__<id>`).
use crate::e2ee::E2eeEnvelope;
use crate::ids::{BoardSlug, ContentHash};
use crate::limits::{MAX_ASSEMBLY_PINS, MAX_BOARD_ROLE, MAX_LABEL, MAX_LIST_ROWS, MAX_NAME};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// glTF 2.0 top-level node name prefix for PCB board members (`pcb__<id>`).
/// Safe under Three.js `PropertyBinding.sanitizeNodeName`.
pub const GLTF_NODE_PREFIX_PCB: &str = "pcb__";
/// glTF 2.0 top-level node name prefix for mechanical assets (`mech__<id>`).
/// Safe under Three.js `PropertyBinding.sanitizeNodeName`.
pub const GLTF_NODE_PREFIX_MECH: &str = "mech__";
/// glTF 2.0 top-level node name prefix for interconnect members (`ic__<id>`).
/// Safe under Three.js `PropertyBinding.sanitizeNodeName`.
pub const GLTF_NODE_PREFIX_IC: &str = "ic__";

/// Build the canonical glTF 2.0 node key for a PCB member (`pcb__<id>`).
pub fn pcb_node_key(id: &str) -> String {
    format!("{GLTF_NODE_PREFIX_PCB}{id}")
}

/// Build the canonical glTF 2.0 node key for a mechanical member (`mech__<id>`).
pub fn mech_node_key(id: &str) -> String {
    format!("{GLTF_NODE_PREFIX_MECH}{id}")
}

/// Build the canonical glTF 2.0 node key for an interconnect member (`ic__<id>`).
pub fn ic_node_key(id: &str) -> String {
    format!("{GLTF_NODE_PREFIX_IC}{id}")
}

/// PCB substrate construction kind (1.12).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BoardSubstrateKind {
    #[default]
    Rigid,
    Flex,
    RigidFlex,
}

impl BoardSubstrateKind {
    pub const ALL: [Self; 3] = [Self::Rigid, Self::Flex, Self::RigidFlex];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rigid => "rigid",
            Self::Flex => "flex",
            Self::RigidFlex => "rigid_flex",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == word)
    }
}

impl fmt::Display for BoardSubstrateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported 3D mechanical asset formats uploaded via CAS (1.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MechanicalFormat {
    Solidcraft,
    Step,
    Glb,
}

impl MechanicalFormat {
    pub const ALL: [Self; 3] = [Self::Solidcraft, Self::Step, Self::Glb];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Solidcraft => "solidcraft",
            Self::Step => "step",
            Self::Glb => "glb",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == word)
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Solidcraft => "solidcraft",
            Self::Step => "step",
            Self::Glb => "glb",
        }
    }
}

impl fmt::Display for MechanicalFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_one() -> f32 {
    1.0
}

/// One pinned PCB revision or mechanical 3D asset inside an assembly snapshot (1.12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssemblyPin {
    Pcb {
        /// Member identifier matching glTF node `pcb__<id>`.
        id: String,
        /// Board slug inside this project.
        board: BoardSlug,
        /// Pinned `.sparksmith` revision SHA-256.
        revision_sha256: ContentHash,
        substrate: BoardSubstrateKind,
        /// Rigid transform `[tx, ty, tz, rx, ry, rz]` in millimetres and degrees.
        transform_mm_deg: [f64; 6],
        /// Optional pinned quantity per assembled unit (preserves historical release BOM).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quantity_per_unit: Option<u32>,
        /// Optional pinned board role label (preserves historical release BOM).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
    Mechanical {
        /// Member identifier matching glTF node `mech__<id>`.
        id: String,
        filename: String,
        format: MechanicalFormat,
        /// CAS blob SHA-256 uploaded via `PUT .../assemblies/blobs/{sha256}`.
        blob_sha256: ContentHash,
        /// Rigid transform `[tx, ty, tz, rx, ry, rz]` in millimetres and degrees.
        transform_mm_deg: [f64; 6],
        /// Default PBR opacity in `0.0..=1.0` (e.g. `0.35` for a translucent mechanical shell).
        #[serde(default = "default_one")]
        default_opacity: f32,
    },
}

impl AssemblyPin {
    /// Validate pin identifiers, transform finiteness, and opacity bounds.
    pub fn check(&self) -> Result<()> {
        let check_id = |id: &str| -> Result<()> {
            if id.trim().is_empty() {
                return Err(Error::Invalid("assembly pin id must not be empty".into()));
            }
            if id.chars().count() > MAX_NAME {
                return Err(Error::TooLarge(format!(
                    "assembly pin id exceeds {MAX_NAME} characters"
                )));
            }
            Ok(())
        };
        let check_transform = |t: &[f64; 6]| -> Result<()> {
            if !t.iter().all(|v| v.is_finite()) {
                return Err(Error::Invalid(
                    "assembly pin transform_mm_deg must contain only finite numbers".into(),
                ));
            }
            Ok(())
        };
        match self {
            Self::Pcb {
                id,
                transform_mm_deg,
                quantity_per_unit,
                role,
                ..
            } => {
                check_id(id)?;
                check_transform(transform_mm_deg)?;
                if matches!(quantity_per_unit, Some(0)) {
                    return Err(Error::Invalid(
                        "assembly pcb pin quantity_per_unit must be at least 1".into(),
                    ));
                }
                if let Some(role) = role
                    && role.chars().count() > MAX_BOARD_ROLE
                {
                    return Err(Error::TooLarge(format!(
                        "assembly pcb pin role exceeds {MAX_BOARD_ROLE} characters"
                    )));
                }
            }
            Self::Mechanical {
                id,
                filename,
                transform_mm_deg,
                default_opacity,
                ..
            } => {
                check_id(id)?;
                if filename.trim().is_empty() {
                    return Err(Error::Invalid(
                        "mechanical pin filename must not be empty".into(),
                    ));
                }
                if filename.chars().count() > MAX_LABEL {
                    return Err(Error::TooLarge(format!(
                        "mechanical pin filename exceeds {MAX_LABEL} characters"
                    )));
                }
                check_transform(transform_mm_deg)?;
                if !default_opacity.is_finite() || !(0.0..=1.0).contains(default_opacity) {
                    return Err(Error::Invalid(
                        "mechanical pin default_opacity must be finite in 0.0..=1.0".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `POST /v1/projects/{pub}/{proj}/assemblies`: publish an immutable holistic
/// 3D product assembly snapshot (1.12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateAssemblyRequest {
    /// `.sparksmith-asm.json` v1 manifest document.
    pub assembly_manifest: serde_json::Value,
    pub child_pins: Vec<AssemblyPin>,
    /// CAS SHA-256 of the Studio PBR `assembly.glb` preview.
    pub preview_glb_sha256: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erc_report: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_bom: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_index: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<E2eeEnvelope>,
}

impl CreateAssemblyRequest {
    /// Validate child pin bounds, transforms, opacities, and optional E2EE header.
    pub fn check(&self) -> Result<()> {
        if self.child_pins.len() > MAX_ASSEMBLY_PINS {
            return Err(Error::TooLarge(format!(
                "assembly child_pins exceeds {MAX_ASSEMBLY_PINS} entries"
            )));
        }
        for pin in &self.child_pins {
            pin.check()?;
        }
        if let Some(e2ee) = &self.e2ee {
            e2ee.check()?;
        }
        Ok(())
    }
}

/// Compact summary of a published assembly snapshot (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssemblySummary {
    pub rev: u64,
    pub preview_glb_sha256: ContentHash,
    #[serde(default)]
    pub pcb_count: u32,
    #[serde(default)]
    pub mechanical_count: u32,
    #[serde(default)]
    pub erc_errors: u32,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<E2eeEnvelope>,
}

/// Full immutable assembly snapshot reply for `POST /v1/projects/{pub}/{proj}/assemblies`
/// and `GET /v1/projects/{pub}/{proj}/assemblies/{rev}` (1.12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssemblySnapshotReply {
    pub rev: u64,
    pub assembly_manifest: serde_json::Value,
    #[serde(default)]
    pub child_pins: Vec<AssemblyPin>,
    pub preview_glb_sha256: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erc_report: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_bom: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_index: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<E2eeEnvelope>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
}

/// `GET /v1/projects/{pub}/{proj}/assemblies` reply (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssemblyListReply {
    #[serde(default)]
    pub assemblies: Vec<AssemblySummary>,
}

impl AssemblyListReply {
    pub fn check(&self) -> Result<()> {
        if self.assemblies.len() > MAX_LIST_ROWS {
            return Err(Error::TooLarge(format!(
                "an assembly list holds at most {MAX_LIST_ROWS} rows"
            )));
        }
        Ok(())
    }
}

/// Receipt returned by `PUT /v1/projects/{pub}/{proj}/assemblies/blobs/{sha256}` (1.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssemblyBlobReceipt {
    pub sha256: ContentHash,
    pub bytes: u64,
}

/// Path selector for `GET /v1/projects/{pub}/{proj}/assemblies/{rev}`:
/// either `"latest"` or a positive canonical integer revision sequence (`1`, `2`, …).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssemblyRev {
    Latest,
    Seq(u64),
}

impl AssemblyRev {
    pub fn parse(word: &str) -> Option<Self> {
        if word == "latest" {
            return Some(Self::Latest);
        }
        let n = word.parse::<u64>().ok()?;
        (n >= 1 && n.to_string() == word).then_some(Self::Seq(n))
    }
}

impl fmt::Display for AssemblyRev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Latest => f.write_str("latest"),
            Self::Seq(n) => write!(f, "{n}"),
        }
    }
}
