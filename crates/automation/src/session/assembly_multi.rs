//! Multi-PCB parametric assembly automation tools (`assembly.ports`,
//! `assembly.check`, `assembly.mate`, `assembly.connect`,
//! `assembly.bridge_net`).
//!
//! Operates directly on the open session's multi-board `.sparksmith` container
//! (all sibling boards and embedded `assemblies/*.json` specs carried by
//! [`ContainerState`]), or — for the mutating actions when `path` is given —
//! on an external `.sparksmith` container or `.sparksmith-asm.json` manifest.
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_assembly::{
    AssemblyCheckOptions, AssemblyConnection, AssemblyFinding, AssemblyMate, AssemblySpec,
    BoardEntry, BoardSourceRef, CompatibilityMode, CompatibilityReport, ConductorKind,
    CrossBoardNet, FfcCableType, HarnessWire, MateConflict, MateKind, MateSolveError, NetBridge,
    NetBridgePurpose, PinMapMode, PortRef, ResolvedAssembly, check_placed_port_compatibility,
    check_resolved_assembly_with_mechanical_meshes, check_resolved_assembly_with_options,
};
use sparksmith_core::diagnostics::Error as CoreError;
use sparksmith_core::format::{
    DEFAULT_BOARD_ID, DEFAULT_BOARD_PREFIX, FILE_VERSION, MultiBoardFile,
};
use sparksmith_core::library::port::{Keying, PortGender, PortInterface};
use sparksmith_core::model::board::BoardFeatureId;
use sparksmith_core::model::{
    AssemblyManifestEntry, BoardManifestEntry, ContainerState, Layer, PreservedEntry, Project,
    ProjectKind,
};
use sparksmith_core::permission::FilePath;
use sparksmith_core::units::{Angle, Nm};
use sparksmith_solidcraft::SolidCraftAssemblySolver;
use sparksmith_solidcraft::mechanical_mesh::AssemblyMechanicals;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DEFAULT_ASSEMBLY_ID: &str = "system";
const DEFAULT_ASSEMBLY_PATH: &str = "assemblies/system.sparksmith-asm.json";
const MAX_ASSEMBLY_MANIFEST_BYTES: u64 = sparksmith_core::format::files::MAX_DOCUMENT_BYTES as u64;

fn invalid(message: impl Into<String>) -> crate::Error {
    CoreError::Invalid(message.into()).into()
}

/// Reference to a mating port: either a structured [`PortRef`] object or a
/// shorthand string (`board:designator:port`, `board:hole_<id>:top|bottom`,
/// or `mech:<id>:<port>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PortRefInput {
    Structured(PortRef),
    Label(String),
}

impl PortRefInput {
    pub fn into_port_ref(self) -> Result<PortRef> {
        match self {
            Self::Structured(port) => Ok(port),
            Self::Label(raw) => parse_port_ref(&raw),
        }
    }
}

/// Parse a shorthand `PortRef` label:
/// - `board:designator:port` -> `PortRef::Component`
/// - `board:hole_<id>:top|bottom` -> `PortRef::BoardHole`
/// - `mech:<mechanical>:<port>` -> `PortRef::Mechanical`
fn parse_port_ref(raw: &str) -> Result<PortRef> {
    let parts: Vec<&str> = raw.split(':').collect();
    let [a, b, c] = parts.as_slice() else {
        return Err(invalid(format!(
            "invalid port ref '{raw}': expected 'board:designator:port', 'board:hole_<id>:top|bottom', or 'mech:<id>:<port>'"
        )));
    };
    if *a == "mech" {
        if b.is_empty() || c.is_empty() {
            return Err(invalid(format!("invalid mechanical port ref '{raw}'")));
        }
        return Ok(PortRef::mechanical(*b, *c));
    }
    if let Some(id_str) = b.strip_prefix("hole_") {
        let id: u32 = id_str
            .parse()
            .map_err(|_| invalid(format!("invalid board hole id in '{raw}'")))?;
        let face = match c.to_ascii_lowercase().as_str() {
            "top" => Layer::Top,
            "bottom" => Layer::Bottom,
            _ => {
                return Err(invalid(format!(
                    "invalid board hole face '{c}' in '{raw}': expected 'top' or 'bottom'"
                )));
            }
        };
        return Ok(PortRef::board_hole(*a, BoardFeatureId(id), face));
    }
    if a.is_empty() || b.is_empty() || c.is_empty() {
        return Err(invalid(format!("invalid component port ref '{raw}'")));
    }
    Ok(PortRef::component(*a, *b, *c))
}

/// Parameters for `assembly.ports`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyPortsParams {
    /// Optional assembly ID or name inside the open multi-board project.
    /// Defaults to the first embedded assembly, or a synthetic view of the open boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
}

/// Resolved 3D frame of a placed mating port in assembly coordinates (mm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedPortFrame {
    pub origin_mm: [f64; 3],
    pub mating_axis: [f64; 3],
    pub index_axis: [f64; 3],
    pub engagement_mm: f64,
}

/// One placed mating port returned by `assembly.ports`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyPortRow {
    pub port_ref: PortRef,
    pub label: String,
    pub board: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
    pub port_id: String,
    pub kind: String,
    pub pin_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pitch_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<PortGender>,
    pub interface: PortInterface,
    pub keying: Keying,
    pub frame: ResolvedPortFrame,
    pub external: bool,
}

/// One compatible pair of ports across distinct bodies in the assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompatiblePortPair {
    pub port_a: String,
    pub port_b: String,
    pub ref_a: PortRef,
    pub ref_b: PortRef,
    pub compatible_modes: Vec<String>,
}

/// Reply returned by `assembly.ports`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyPortsReply {
    pub assembly: String,
    pub port_count: usize,
    pub ports: Vec<AssemblyPortRow>,
    pub compatible_pairs: Vec<CompatiblePortPair>,
}

/// Parameters for `assembly.check`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyCheckParams {
    /// Optional assembly ID or name inside the open multi-board project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    /// Optional minimum 3D mechanical clearance threshold override in millimetres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_clearance_mm: Option<f64>,
    /// When `true`, test realistic swept mating-plug + cable-overmold envelopes
    /// on every unmated external `MatingPort` against solid enclosure meshes.
    #[serde(default)]
    pub check_mating_plugs: bool,
}

/// Reply returned by `assembly.check`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyCheckReply {
    pub assembly: String,
    pub passed: bool,
    pub dof: BTreeMap<String, usize>,
    pub conflicts: Vec<MateConflict>,
    pub solver_errors: Vec<MateSolveError>,
    pub diagnostics: Vec<AssemblyFinding>,
    pub nets: Vec<CrossBoardNet>,
    pub net_bridges: Vec<NetBridge>,
    pub errors: usize,
    pub warnings: usize,
}

/// Parameters for `assembly.mate`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyMateParams {
    /// Optional assembly ID or name inside the target multi-board project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    /// Optional `.sparksmith` container or `.sparksmith-asm.json` manifest path.
    /// Defaults to the open session's project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<FilePath>,
    /// Mate identifier (replaces an existing mate with the same id; auto-generated when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// First mating port (`PortRef` or `"board:designator:port"` label).
    pub from: PortRefInput,
    /// Second mating port (`PortRef` or `"board:designator:port"` label).
    pub to: PortRefInput,
    /// Kinematic constraint kind (`rigid`, `coaxial`, `planar_flush`, or `slider`).
    #[serde(default)]
    pub kind: MateKind,
    /// Optional axial offset in nanometres along `from`'s `+mating_axis` (default `0`).
    #[serde(default)]
    pub offset_nm: Nm,
    /// Optional discrete clocking rotation about `mating_axis` in millidegrees (default `0`).
    #[serde(default)]
    pub rotation_mdeg: Angle,
    /// Keep the mate recorded without enforcing it in the solver.
    #[serde(default)]
    pub suppressed: bool,
}

/// Reply returned by `assembly.mate`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyMateReply {
    pub assembly: String,
    pub mate: AssemblyMate,
    pub mate_count: usize,
    pub compatibility: CompatibilityReport,
    pub dof: BTreeMap<String, usize>,
    pub conflicts: Vec<MateConflict>,
    pub solver_errors: Vec<MateSolveError>,
}

/// Kind of electrical/physical interconnect created by `assembly.connect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AssemblyConnectionKind {
    DirectMate,
    FlexInterconnect,
    CableHarness,
}

fn default_ffc_cable_type() -> FfcCableType {
    FfcCableType::SameSideTypeA
}

/// Parameters for `assembly.connect`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyConnectParams {
    /// Optional assembly ID or name inside the target multi-board project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    /// Optional `.sparksmith` container or `.sparksmith-asm.json` manifest path.
    /// Defaults to the open session's project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<FilePath>,
    /// Connection identifier (replaces an existing connection with the same id; auto-generated when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Source mating port (`PortRef` or `"board:designator:port"` label).
    pub from: PortRefInput,
    /// Destination mating port (`PortRef` or `"board:designator:port"` label).
    pub to: PortRefInput,
    /// Interconnect type: `direct_mate`, `flex_interconnect`, or `cable_harness`.
    pub kind: AssemblyConnectionKind,
    /// Pin-mapping mode for `direct_mate` (defaults to `auto_from_geometry`).
    #[serde(default)]
    pub pin_map: PinMapMode,
    /// Contact orientation for `flex_interconnect` (`same_side_type_a` or `opposite_side_type_d`).
    #[serde(default = "default_ffc_cable_type")]
    pub cable_type: FfcCableType,
    /// FFC ribbon thickness in nanometres (defaults to 0.30 mm = `300_000` nm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thickness_nm: Option<Nm>,
    /// Minimum FFC bend radius in nanometres (defaults to 2.0 mm = `2_000_000` nm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bend_radius_nm: Option<Nm>,
    /// Optional nominal FFC ribbon length in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nominal_length_nm: Option<Nm>,
    /// FFC service-loop slack in nanometres (defaults to 8.0 mm = `8_000_000` nm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_nm: Option<Nm>,
    /// Optional FFC cable MPN / part number for unified BOM rollup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_number: Option<String>,
    /// Display name for `cable_harness` (defaults to connection id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional braided sleeve / jacket label for `cable_harness`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeve: Option<String>,
    /// Explicit wires for `cable_harness`; when empty, 1:1 24 AWG discrete wires are generated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wires: Vec<HarnessWire>,
    /// Mark this connection as galvanically isolated (suppresses return-path warning).
    #[serde(default)]
    pub isolated: bool,
}

/// Reply returned by `assembly.connect`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyConnectReply {
    pub assembly: String,
    pub connection: AssemblyConnection,
    pub connection_count: usize,
    pub compatibility: CompatibilityReport,
    pub cross_board_net_count: usize,
    pub errors: usize,
    pub warnings: usize,
}

/// Parameters for `assembly.bridge_net`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyBridgeNetParams {
    /// Optional assembly ID or name inside the target multi-board project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    /// Optional `.sparksmith` container or `.sparksmith-asm.json` manifest path.
    /// Defaults to the open session's project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<FilePath>,
    /// Net bridge identifier (replaces an existing bridge with the same id; auto-generated when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional connection ID that carries this cross-board bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// First board ID in the assembly.
    pub board_a: String,
    /// Net name on `board_a`.
    pub net_a: String,
    /// Second board ID in the assembly.
    pub board_b: String,
    /// Net name on `board_b`.
    pub net_b: String,
    /// Engineering reason for joining two differently named nets across boards.
    #[serde(default)]
    pub purpose: NetBridgePurpose,
    /// Optional review note explaining the bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Reply returned by `assembly.bridge_net`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyBridgeNetReply {
    pub assembly: String,
    pub net_bridge: NetBridge,
    pub net_bridge_count: usize,
    pub remaining_net_name_mismatches: usize,
    pub errors: usize,
    pub warnings: usize,
}

enum LoadedTarget {
    InSession {
        entry_id: String,
        entry_path: String,
    },
    ContainerFile {
        path: PathBuf,
        multi: Box<MultiBoardFile>,
        entry_id: String,
        entry_path: String,
    },
    ManifestFile {
        path: PathBuf,
    },
}

struct LoadedAssembly {
    spec: AssemblySpec,
    projects: BTreeMap<String, Project>,
    target: LoadedTarget,
}

fn interface_summary(interface: &PortInterface) -> (&'static str, Option<Nm>, Option<PortGender>) {
    match interface {
        PortInterface::FfcFpc { pitch_nm, .. } => ("ffc_fpc", Some(*pitch_nm), None),
        PortInterface::PinHeader {
            pitch_nm, gender, ..
        } => ("pin_header", Some(*pitch_nm), Some(*gender)),
        PortInterface::Mezzanine {
            pitch_nm, gender, ..
        } => ("mezzanine", Some(*pitch_nm), Some(*gender)),
        PortInterface::WireToBoard {
            pitch_nm, gender, ..
        } => ("wire_to_board", Some(*pitch_nm), Some(*gender)),
        PortInterface::PanelIo { gender, .. } => ("panel_io", None, Some(*gender)),
        PortInterface::ThreadedFastener { gender, .. } => {
            ("threaded_fastener", None, Some(*gender))
        }
        PortInterface::ClearanceHole { .. } => ("clearance_hole", None, None),
        PortInterface::AlignmentFeature { gender, .. } => {
            ("alignment_feature", None, Some(*gender))
        }
        PortInterface::Custom { gender, .. } => ("custom", None, Some(*gender)),
    }
}

fn port_id_of(port_ref: &PortRef) -> String {
    match port_ref {
        PortRef::Component { port, .. } | PortRef::Mechanical { port, .. } => port.clone(),
        PortRef::BoardHole {
            feature_id, face, ..
        } => {
            let side = match face {
                Layer::Top => "top",
                Layer::Bottom => "bottom",
            };
            format!("hole_{}:{side}", feature_id.0)
        }
        PortRef::FaceFrame {
            body,
            body_name,
            face_name,
            ..
        } => {
            let body_label = body_name.as_deref().unwrap_or(body.as_str());
            match face_name.as_deref() {
                Some(face) if !face.is_empty() => format!("{body_label}:{face}"),
                _ => format!("{body_label}:face"),
            }
        }
    }
}

fn compatibility_modes_for_pair(
    a: &sparksmith_core::interface::package::PlacedPort,
    b: &sparksmith_core::interface::package::PlacedPort,
) -> Vec<String> {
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
            let report = check_placed_port_compatibility(a, b, mode);
            report.compatible.then(|| label.to_owned())
        })
        .collect()
}

fn synthesize_spec_from_multi(multi: &MultiBoardFile, name: &str) -> AssemblySpec {
    let mut entries = Vec::new();
    for (idx, board) in multi.board_entries.iter().enumerate() {
        entries.push(BoardEntry {
            id: board.id.clone(),
            title: Some(board.name.clone()),
            prefix: None,
            board_id: Some(board.id.clone()),
            project_path: None,
            grounded: idx == 0,
            initial_pose: Default::default(),
            thickness_override_nm: None,
            substrate: Default::default(),
            bend_angle_overrides_mdeg: BTreeMap::new(),
        });
    }
    if entries.is_empty() {
        for (idx, slug) in multi.boards.keys().enumerate() {
            entries.push(BoardEntry {
                id: slug.clone(),
                title: None,
                prefix: None,
                board_id: Some(slug.clone()),
                project_path: None,
                grounded: idx == 0,
                initial_pose: Default::default(),
                thickness_override_nm: None,
                substrate: Default::default(),
                bend_angle_overrides_mdeg: BTreeMap::new(),
            });
        }
    }
    let display = if name.trim().is_empty() {
        "Assembly"
    } else {
        name
    };
    AssemblySpec::new(display, entries)
}

fn select_container_assembly(
    multi: &MultiBoardFile,
    requested: Option<&str>,
) -> Result<(AssemblySpec, String, String)> {
    let matched: Option<(String, String)> = if let Some(wanted) = requested {
        if let Some(entry) = multi
            .assemblies
            .iter()
            .find(|a| a.id == wanted || a.name == wanted || a.path == wanted)
        {
            Some((entry.id.clone(), entry.path.clone()))
        } else if multi.extra_entries.contains_key(wanted) {
            Some((wanted.to_owned(), wanted.to_owned()))
        } else {
            return Err(invalid(format!(
                "assembly '{wanted}' not found in project container"
            )));
        }
    } else if let Some(first) = multi.assemblies.first() {
        Some((first.id.clone(), first.path.clone()))
    } else {
        multi
            .extra_entries
            .keys()
            .find(|k| k.starts_with("assemblies/") && k.ends_with(".json"))
            .map(|k| (DEFAULT_ASSEMBLY_ID.to_owned(), k.clone()))
    };

    if let Some((entry_id, entry_path)) = matched {
        if let Some(preserved) = multi.extra_entries.get(&entry_path) {
            let spec: AssemblySpec = serde_json::from_slice(preserved.as_slice())
                .map_err(|e| invalid(format!("invalid embedded assembly '{entry_path}': {e}")))?;
            spec.validate().map_err(invalid)?;
            return Ok((spec, entry_id, entry_path));
        }
        return Err(invalid(format!(
            "manifest lists assembly '{entry_id}' at '{entry_path}', but the file is missing from the container"
        )));
    }

    let spec = synthesize_spec_from_multi(multi, &multi.name);
    spec.validate().map_err(invalid)?;
    Ok((
        spec,
        DEFAULT_ASSEMBLY_ID.to_owned(),
        DEFAULT_ASSEMBLY_PATH.to_owned(),
    ))
}

fn resolve_and_check_external_path(
    command: &str,
    raw_path: &str,
    base_dir: Option<&Path>,
    grant: Option<&crate::Grant>,
) -> Result<PathBuf> {
    let p = Path::new(raw_path);
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(dir) = base_dir {
        dir.join(p)
    } else if let Some(grant) = grant {
        return Err(crate::Error::Refused(Box::new(crate::gate::outside(
            command, raw_path, grant,
        ))));
    } else {
        p.to_path_buf()
    };
    if let Some(grant) = grant {
        let abs = if full.is_absolute() {
            full.clone()
        } else {
            std::path::absolute(&full).unwrap_or_else(|_| full.clone())
        };
        crate::gate::check_path_in_grant(command, &abs, grant).map_err(crate::Error::Refused)?;
    }
    Ok(full)
}

fn read_manifest_bounded(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|e| {
        invalid(format!(
            "cannot read assembly manifest '{}': {e}",
            path.display()
        ))
    })?;
    if file
        .metadata()
        .is_ok_and(|m| m.len() > MAX_ASSEMBLY_MANIFEST_BYTES)
    {
        return Err(invalid(format!(
            "assembly manifest '{}' exceeds {MAX_ASSEMBLY_MANIFEST_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ASSEMBLY_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            invalid(format!(
                "cannot read assembly manifest '{}': {e}",
                path.display()
            ))
        })?;
    if bytes.len() as u64 > MAX_ASSEMBLY_MANIFEST_BYTES {
        return Err(invalid(format!(
            "assembly manifest '{}' exceeds {MAX_ASSEMBLY_MANIFEST_BYTES} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

fn collect_projects_for_spec(
    command: &str,
    spec: &AssemblySpec,
    multi: Option<&MultiBoardFile>,
    base_dir: Option<&Path>,
    grant: Option<&crate::Grant>,
) -> Result<BTreeMap<String, Project>> {
    let mut projects = BTreeMap::new();
    for entry in &spec.boards {
        match entry.source_ref() {
            Some(BoardSourceRef::ContainerBoard { board_id }) => {
                let Some(container) = multi else {
                    return Err(invalid(format!(
                        "board '{}' references in-container board 'boards/{board_id}', but no .sparksmith container is loaded",
                        entry.id
                    )));
                };
                let file = container.boards.get(board_id).ok_or_else(|| {
                    invalid(format!(
                        "board '{}' references missing container board '{board_id}'",
                        entry.id
                    ))
                })?;
                projects.insert(entry.id.clone(), file.project.clone());
            }
            Some(BoardSourceRef::ExternalProject {
                project_path,
                board_id,
            }) => {
                let full =
                    resolve_and_check_external_path(command, project_path, base_dir, grant)?;
                let project = if let Some(slug) = board_id {
                    let loaded = sparksmith_io::persistence::read_multi_board_project(&full)
                        .map_err(|e| {
                            invalid(format!(
                                "cannot load board '{}' from '{}': {e}",
                                entry.id,
                                full.display()
                            ))
                        })?;
                    loaded
                        .boards
                        .get(slug)
                        .ok_or_else(|| {
                            invalid(format!(
                                "board '{}' slug '{slug}' not found in '{}'",
                                entry.id,
                                full.display()
                            ))
                        })?
                        .project
                        .clone()
                } else {
                    sparksmith_io::persistence::read_project(&full)
                        .map_err(|e| {
                            invalid(format!(
                                "cannot load board '{}' from '{}': {e}",
                                entry.id,
                                full.display()
                            ))
                        })?
                        .project
                };
                projects.insert(entry.id.clone(), project);
            }
            None => {
                return Err(invalid(format!(
                    "board '{}' has neither board_id nor project_path",
                    entry.id
                )));
            }
        }
    }
    Ok(projects)
}

fn is_container_path(path: &Path) -> bool {
    path.is_dir()
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sparksmith"))
}

impl Session {
    fn load_assembly_target(
        &self,
        command: &str,
        path: Option<&FilePath>,
        requested_assembly: Option<&str>,
    ) -> Result<LoadedAssembly> {
        let grant = self.active_grant();
        if let Some(given) = path {
            let resolved = self.assembly_path(given.as_str());
            if let Some(grant) = grant {
                let abs = if resolved.is_absolute() {
                    resolved.clone()
                } else {
                    std::path::absolute(&resolved).unwrap_or_else(|_| resolved.clone())
                };
                crate::gate::check_path_in_grant(command, &abs, grant)
                    .map_err(crate::Error::Refused)?;
            }
            if is_container_path(&resolved) {
                let multi = sparksmith_io::persistence::read_multi_board_project(&resolved)
                    .map_err(|e| {
                        invalid(format!(
                            "cannot open multi-board project '{}': {e}",
                            resolved.display()
                        ))
                    })?;
                let (spec, entry_id, entry_path) =
                    select_container_assembly(&multi, requested_assembly)?;
                let projects = collect_projects_for_spec(
                    command,
                    &spec,
                    Some(&multi),
                    resolved.parent(),
                    grant,
                )?;
                return Ok(LoadedAssembly {
                    spec,
                    projects,
                    target: LoadedTarget::ContainerFile {
                        path: resolved,
                        multi: Box::new(multi),
                        entry_id,
                        entry_path,
                    },
                });
            }

            let bytes = read_manifest_bounded(&resolved)?;
            let spec: AssemblySpec = serde_json::from_slice(&bytes).map_err(|e| {
                invalid(format!(
                    "invalid assembly manifest '{}': {e}",
                    resolved.display()
                ))
            })?;
            spec.validate().map_err(invalid)?;
            let projects =
                collect_projects_for_spec(command, &spec, None, resolved.parent(), grant)?;
            return Ok(LoadedAssembly {
                spec,
                projects,
                target: LoadedTarget::ManifestFile { path: resolved },
            });
        }

        let multi = MultiBoardFile::from_editor_file(self.engine.to_file())?;
        let (spec, entry_id, entry_path) = select_container_assembly(&multi, requested_assembly)?;
        let base_dir = self.path.as_deref().and_then(Path::parent);
        let projects = collect_projects_for_spec(command, &spec, Some(&multi), base_dir, grant)?;
        Ok(LoadedAssembly {
            spec,
            projects,
            target: LoadedTarget::InSession {
                entry_id,
                entry_path,
            },
        })
    }

    fn persist_assembly_target(&mut self, loaded: LoadedAssembly) -> Result<()> {
        loaded.spec.validate().map_err(invalid)?;
        let bytes = serde_json::to_vec_pretty(&loaded.spec)?;
        match loaded.target {
            LoadedTarget::ManifestFile { path } => {
                sparksmith_io::persistence::atomic_write(&path, &bytes)?;
                Ok(())
            }
            LoadedTarget::ContainerFile {
                path,
                mut multi,
                entry_id,
                entry_path,
            } => {
                if !multi.assemblies.iter().any(|a| a.path == entry_path) {
                    multi.assemblies.push(AssemblyManifestEntry {
                        id: entry_id,
                        name: loaded.spec.name.clone(),
                        path: entry_path.clone(),
                    });
                }
                multi
                    .extra_entries
                    .insert(entry_path, PreservedEntry::Text(Arc::from(bytes)));
                sparksmith_io::persistence::write_multi_board_project(&path, &multi)?;
                Ok(())
            }
            LoadedTarget::InSession {
                entry_id,
                entry_path,
            } => {
                let project = self.engine.project();
                let mut container = match project.container_state() {
                    Some(existing) => existing.clone(),
                    None => ContainerState {
                        active_board_id: DEFAULT_BOARD_ID.to_owned(),
                        active_board_path: DEFAULT_BOARD_PREFIX.to_owned(),
                        kind: ProjectKind::Project,
                        min_reader_version: FILE_VERSION,
                        required_features: Vec::new(),
                        boards: vec![BoardManifestEntry {
                            id: DEFAULT_BOARD_ID.to_owned(),
                            name: project.name.clone(),
                            path: DEFAULT_BOARD_PREFIX.to_owned(),
                        }],
                        assemblies: Vec::new(),
                        mechanical: Vec::new(),
                        extensions: BTreeMap::new(),
                        preserved_entries: BTreeMap::new(),
                    },
                };
                if !container.assemblies.iter().any(|a| a.path == entry_path) {
                    container.assemblies.push(AssemblyManifestEntry {
                        id: entry_id,
                        name: loaded.spec.name.clone(),
                        path: entry_path.clone(),
                    });
                }
                container
                    .preserved_entries
                    .insert(entry_path, PreservedEntry::Text(Arc::from(bytes)));
                self.engine.set_container_state(Some(container));
                Ok(())
            }
        }
    }

    fn load_assembly_mechanicals(
        &self,
        command: &str,
        loaded: &LoadedAssembly,
    ) -> Result<AssemblyMechanicals> {
        let grant = self.active_grant();
        let check_linked_mechanicals = |base_dir: Option<&Path>,
                                        container_bytes: &BTreeMap<String, &[u8]>|
         -> Result<AssemblySpec> {
            let mut checked_spec = loaded.spec.clone();
            if grant.is_some() {
                for lm in &mut checked_spec.linked_mechanicals {
                    let Some(raw) = lm
                        .design_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let in_container = container_bytes.contains_key(raw.as_str())
                        || container_bytes.contains_key(&format!("mechanical/{raw}"));
                    if in_container && base_dir.is_none() {
                        // In-memory container payload only: do not probe CWD on disk.
                        lm.design_path = None;
                        continue;
                    }
                    if resolve_and_check_external_path(command, &raw, base_dir, grant).is_err() {
                        if in_container {
                            lm.design_path = None;
                        } else {
                            resolve_and_check_external_path(command, &raw, base_dir, grant)?;
                        }
                    }
                }
            }
            Ok(checked_spec)
        };
        match &loaded.target {
            LoadedTarget::ManifestFile { path } => {
                let empty = BTreeMap::new();
                let spec = check_linked_mechanicals(path.parent(), &empty)?;
                Ok(AssemblyMechanicals::load(&spec, path.parent(), &empty, &[]))
            }
            LoadedTarget::ContainerFile { path, multi, .. } => {
                let container_bytes: BTreeMap<String, &[u8]> = multi
                    .extra_entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_slice()))
                    .collect();
                let manifest: Vec<(String, String)> = multi
                    .mechanical
                    .iter()
                    .map(|m| (m.id.clone(), m.path.clone()))
                    .collect();
                let spec = check_linked_mechanicals(path.parent(), &container_bytes)?;
                Ok(AssemblyMechanicals::load(
                    &spec,
                    path.parent(),
                    &container_bytes,
                    &manifest,
                ))
            }
            LoadedTarget::InSession { .. } => {
                let base_dir = self.path.as_deref().and_then(Path::parent);
                if let Some(container) = self.engine.project().container_state() {
                    let container_bytes: BTreeMap<String, &[u8]> = container
                        .preserved_entries
                        .iter()
                        .map(|(k, v)| (k.clone(), v.as_slice()))
                        .collect();
                    let manifest: Vec<(String, String)> = container
                        .mechanical
                        .iter()
                        .map(|m| (m.id.clone(), m.path.clone()))
                        .collect();
                    let spec = check_linked_mechanicals(base_dir, &container_bytes)?;
                    Ok(AssemblyMechanicals::load(
                        &spec,
                        base_dir,
                        &container_bytes,
                        &manifest,
                    ))
                } else {
                    let empty = BTreeMap::new();
                    let spec = check_linked_mechanicals(base_dir, &empty)?;
                    Ok(AssemblyMechanicals::load(&spec, base_dir, &empty, &[]))
                }
            }
        }
    }

    /// `assembly.ports`: list all placed mating ports and compatible port pairs.
    pub(super) fn assembly_ports(&self, params: AssemblyPortsParams) -> Result<Value> {
        let loaded = self.load_assembly_target("assembly.ports", None, params.assembly.as_deref())?;
        let mechanicals = self.load_assembly_mechanicals("assembly.ports", &loaded)?;
        let mech_ports = mechanicals.named_origin_ports();
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let resolved = ResolvedAssembly::solve_with(
            &loaded.spec,
            &refs,
            &mech_ports,
            &SolidCraftAssemblySolver,
        )
        .map_err(invalid)?;
        let ports = resolved.all_resolved_ports(&loaded.spec, &refs);

        let rows: Vec<AssemblyPortRow> = ports
            .iter()
            .map(|rp| {
                let (kind, pitch_nm, gender) = interface_summary(&rp.local.interface);
                AssemblyPortRow {
                    port_ref: rp.port_ref.clone(),
                    label: rp.port_ref.display_label(),
                    board: rp.port_ref.body_key().0.to_owned(),
                    refdes: rp.port_ref.designator().map(str::to_owned),
                    port_id: port_id_of(&rp.port_ref),
                    kind: kind.to_owned(),
                    pin_count: rp.contacts.len(),
                    pitch_nm,
                    gender,
                    interface: rp.local.interface.clone(),
                    keying: rp.local.keying.clone(),
                    frame: ResolvedPortFrame {
                        origin_mm: rp.origin_mm,
                        mating_axis: rp.mating_axis,
                        index_axis: rp.index_axis,
                        engagement_mm: rp.local.engagement_mm,
                    },
                    external: rp.local.external,
                }
            })
            .collect();

        let mut compatible_pairs = Vec::new();
        for i in 0..ports.len() {
            for j in (i + 1)..ports.len() {
                let (Some(pa), Some(pb)) = (ports.get(i), ports.get(j)) else {
                    continue;
                };
                if pa.port_ref.body_key() == pb.port_ref.body_key() {
                    continue;
                }
                let modes = compatibility_modes_for_pair(&pa.local, &pb.local);
                if !modes.is_empty() {
                    compatible_pairs.push(CompatiblePortPair {
                        port_a: pa.port_ref.display_label(),
                        port_b: pb.port_ref.display_label(),
                        ref_a: pa.port_ref.clone(),
                        ref_b: pb.port_ref.clone(),
                        compatible_modes: modes,
                    });
                }
            }
        }

        let reply = AssemblyPortsReply {
            assembly: loaded.spec.name,
            port_count: rows.len(),
            ports: rows,
            compatible_pairs,
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `assembly.check`: solve mates with SolidCraft, build cross-board net graph,
    /// and run 3D interconnect & port-keepout collision ERC.
    pub(super) fn assembly_check(&self, params: AssemblyCheckParams) -> Result<Value> {
        let mut loaded =
            self.load_assembly_target("assembly.check", None, params.assembly.as_deref())?;
        if let Some(mm) = params.min_clearance_mm {
            if !mm.is_finite() || mm < 0.0 {
                return Err(invalid(
                    "min_clearance_mm must be a non-negative finite number",
                ));
            }
            loaded.spec.min_clearance_nm =
                Some(Nm::from_mm_f64_rounded(mm).map_err(|e| invalid(e.to_string()))?);
        }
        let mechanicals = self.load_assembly_mechanicals("assembly.check", &loaded)?;
        let mech_ports = mechanicals.named_origin_ports();
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let resolved = ResolvedAssembly::solve_with(
            &loaded.spec,
            &refs,
            &mech_ports,
            &SolidCraftAssemblySolver,
        )
        .map_err(invalid)?;
        let mech_meshes = mechanicals.solid_meshes(&resolved);
        let report = check_resolved_assembly_with_options(
            &loaded.spec,
            &resolved,
            &refs,
            &mech_meshes,
            AssemblyCheckOptions {
                check_mating_plugs: params.check_mating_plugs,
            },
        )
        .map_err(invalid)?;
        let dof: BTreeMap<String, usize> = resolved
            .boards
            .iter()
            .map(|(k, v)| (k.clone(), v.dof))
            .collect();
        let errors = report.errors().count();
        let warnings = report.warnings().count();
        let passed =
            report.passed() && resolved.conflicts.is_empty() && resolved.solver_errors.is_empty();
        let reply = AssemblyCheckReply {
            assembly: loaded.spec.name,
            passed,
            dof,
            conflicts: resolved.conflicts,
            solver_errors: resolved.solver_errors,
            diagnostics: report.findings,
            nets: report.net_graph.nets,
            net_bridges: loaded.spec.net_bridges,
            errors,
            warnings,
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `assembly.mate`: add or update a PortRef-anchored mechanical mate and verify solve status.
    pub(super) fn assembly_mate(&mut self, params: AssemblyMateParams) -> Result<Value> {
        let mut loaded = self.load_assembly_target(
            "assembly.mate",
            params.path.as_ref(),
            params.assembly.as_deref(),
        )?;
        let port_a = params.from.into_port_ref()?;
        let port_b = params.to.into_port_ref()?;
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();

        let pre_resolved =
            ResolvedAssembly::solve_with_solver(&loaded.spec, &refs, &SolidCraftAssemblySolver)
                .map_err(invalid)?;
        let rp_a = pre_resolved.resolve_port(&port_a, &refs).map_err(invalid)?;
        let rp_b = pre_resolved.resolve_port(&port_b, &refs).map_err(invalid)?;
        let compat = check_placed_port_compatibility(
            &rp_a.local,
            &rp_b.local,
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: params.rotation_mdeg,
            },
        );
        if !compat.compatible {
            let msg = compat
                .issues
                .iter()
                .map(|i| i.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(invalid(format!("incompatible mate ports: {msg}")));
        }

        let replace_existing = params.id.is_some();
        let id = params
            .id
            .unwrap_or_else(|| loaded.spec.next_mate_id("mate_"));
        let mate = AssemblyMate {
            id: id.clone(),
            port_a,
            port_b,
            kind: params.kind,
            clocking_mdeg: params.rotation_mdeg,
            offset_nm: params.offset_nm,
            suppressed: params.suppressed,
        };
        if replace_existing {
            loaded.spec.mates.retain(|m| m.id != id);
        }
        loaded.spec.mates.push(mate.clone());
        loaded.spec.validate().map_err(invalid)?;

        let resolved =
            ResolvedAssembly::solve_with_solver(&loaded.spec, &refs, &SolidCraftAssemblySolver)
                .map_err(invalid)?;
        let dof: BTreeMap<String, usize> = resolved
            .boards
            .iter()
            .map(|(k, v)| (k.clone(), v.dof))
            .collect();
        let assembly = loaded.spec.name.clone();
        let mate_count = loaded.spec.mates.len();
        self.persist_assembly_target(loaded)?;

        let reply = AssemblyMateReply {
            assembly,
            mate,
            mate_count,
            compatibility: compat,
            dof,
            conflicts: resolved.conflicts,
            solver_errors: resolved.solver_errors,
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `assembly.connect`: add or update a DirectMate, FlexInterconnect, or CableHarness connection.
    pub(super) fn assembly_connect(&mut self, params: AssemblyConnectParams) -> Result<Value> {
        let mut loaded = self.load_assembly_target(
            "assembly.connect",
            params.path.as_ref(),
            params.assembly.as_deref(),
        )?;
        let port_a = params.from.into_port_ref()?;
        let port_b = params.to.into_port_ref()?;
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();

        let resolved =
            ResolvedAssembly::solve_with_solver(&loaded.spec, &refs, &SolidCraftAssemblySolver)
                .map_err(invalid)?;
        let rp_a = resolved.resolve_port(&port_a, &refs).map_err(invalid)?;
        let rp_b = resolved.resolve_port(&port_b, &refs).map_err(invalid)?;

        let replace_existing = params.id.is_some();
        let (connection, compat) = match params.kind {
            AssemblyConnectionKind::DirectMate => {
                let compat = check_placed_port_compatibility(
                    &rp_a.local,
                    &rp_b.local,
                    CompatibilityMode::DirectMate {
                        clocking_mdeg: Angle::ZERO,
                    },
                );
                if !compat.compatible {
                    let msg = compat
                        .issues
                        .iter()
                        .map(|i| i.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(invalid(format!("incompatible direct_mate ports: {msg}")));
                }
                let id = params
                    .id
                    .unwrap_or_else(|| loaded.spec.next_connection_id("b2b_"));
                (
                    AssemblyConnection::DirectMate {
                        id,
                        port_a,
                        port_b,
                        pin_map: params.pin_map,
                        isolated: params.isolated,
                    },
                    compat,
                )
            }
            AssemblyConnectionKind::FlexInterconnect => {
                let thickness_nm = match params.thickness_nm {
                    Some(nm) => nm,
                    None => Nm::new(300_000).map_err(|e| invalid(e.to_string()))?,
                };
                let min_bend_radius_nm = match params.min_bend_radius_nm {
                    Some(nm) => nm,
                    None => Nm::new(2_000_000).map_err(|e| invalid(e.to_string()))?,
                };
                let slack_nm = match params.slack_nm {
                    Some(nm) => nm,
                    None => Nm::new(8_000_000).map_err(|e| invalid(e.to_string()))?,
                };
                let compat = check_placed_port_compatibility(
                    &rp_a.local,
                    &rp_b.local,
                    CompatibilityMode::FlexInterconnect {
                        cable_thickness_nm: Some(thickness_nm),
                    },
                );
                if !compat.compatible {
                    let msg = compat
                        .issues
                        .iter()
                        .map(|i| i.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(invalid(format!("incompatible FFC ports: {msg}")));
                }
                let id = params
                    .id
                    .unwrap_or_else(|| loaded.spec.next_connection_id("ffc_"));
                (
                    AssemblyConnection::FlexInterconnect {
                        id,
                        port_a,
                        port_b,
                        cable_type: params.cable_type,
                        thickness_nm,
                        min_bend_radius_nm,
                        nominal_length_nm: params.nominal_length_nm,
                        slack_nm,
                        waypoints_nm: Vec::new(),
                        part_number: params.part_number,
                        expect_pin1_to_pin1: true,
                        isolated: params.isolated,
                    },
                    compat,
                )
            }
            AssemblyConnectionKind::CableHarness => {
                let compat = check_placed_port_compatibility(
                    &rp_a.local,
                    &rp_b.local,
                    CompatibilityMode::CableHarness,
                );
                if !compat.compatible {
                    let msg = compat
                        .issues
                        .iter()
                        .map(|i| i.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(invalid(format!("incompatible cable_harness ports: {msg}")));
                }
                let id = params
                    .id
                    .unwrap_or_else(|| loaded.spec.next_connection_id("harness_"));
                let name = params.name.unwrap_or_else(|| id.clone());
                let mut wires = params.wires;
                if wires.is_empty() {
                    let count = rp_a.contacts.len().min(rp_b.contacts.len()).max(1);
                    for idx in 1..=count {
                        wires.push(HarnessWire {
                            wire_id: format!("W{idx}"),
                            from_port: port_a.clone(),
                            from_pin: idx.to_string(),
                            to_port: port_b.clone(),
                            to_pin: idx.to_string(),
                            awg: 24,
                            color: "GRY".into(),
                            signal_hint: None,
                            waypoints_override_nm: None,
                            conductor_kind: ConductorKind::DiscreteWire,
                        });
                    }
                }
                let extra_termination_length_nm =
                    Nm::new(10_000_000).map_err(|e| invalid(e.to_string()))?;
                (
                    AssemblyConnection::CableHarness {
                        id,
                        name,
                        wires,
                        waypoints_nm: Vec::new(),
                        extra_termination_length_nm,
                        sleeve: params.sleeve,
                        isolated: params.isolated,
                    },
                    compat,
                )
            }
        };

        let conn_id = connection.id().to_owned();
        if replace_existing {
            loaded.spec.connections.retain(|c| c.id() != conn_id);
        }
        loaded.spec.connections.push(connection.clone());
        loaded.spec.validate().map_err(invalid)?;

        let mechanicals = self.load_assembly_mechanicals("assembly.connect", &loaded)?;
        let mech_ports = mechanicals.named_origin_ports();
        let resolved_after = ResolvedAssembly::solve_with(
            &loaded.spec,
            &refs,
            &mech_ports,
            &SolidCraftAssemblySolver,
        )
        .map_err(invalid)?;
        let mech_meshes = mechanicals.solid_meshes(&resolved_after);
        let report = check_resolved_assembly_with_mechanical_meshes(
            &loaded.spec,
            &resolved_after,
            &refs,
            &mech_meshes,
        )
        .map_err(invalid)?;
        let assembly = loaded.spec.name.clone();
        let connection_count = loaded.spec.connections.len();
        let cross_board_net_count = report.net_graph.nets.len();
        let errors = report.errors().count();
        let warnings = report.warnings().count();
        self.persist_assembly_target(loaded)?;

        let reply = AssemblyConnectReply {
            assembly,
            connection,
            connection_count,
            compatibility: compat,
            cross_board_net_count,
            errors,
            warnings,
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `assembly.bridge_net`: create or update an explicit cross-board NetBridge.
    pub(super) fn assembly_bridge_net(&mut self, params: AssemblyBridgeNetParams) -> Result<Value> {
        let mut loaded = self.load_assembly_target(
            "assembly.bridge_net",
            params.path.as_ref(),
            params.assembly.as_deref(),
        )?;
        let replace_existing = params.id.is_some();
        let id = params
            .id
            .unwrap_or_else(|| loaded.spec.next_bridge_id("bridge_"));
        let bridge = NetBridge {
            id: id.clone(),
            connection_id: params.connection_id,
            board_a: params.board_a,
            net_a: params.net_a,
            board_b: params.board_b,
            net_b: params.net_b,
            purpose: params.purpose,
            note: params.note,
        };
        if replace_existing {
            loaded.spec.net_bridges.retain(|b| b.id != id);
        }
        loaded.spec.net_bridges.push(bridge.clone());
        loaded.spec.validate().map_err(invalid)?;

        let mechanicals = self.load_assembly_mechanicals("assembly.bridge_net", &loaded)?;
        let mech_ports = mechanicals.named_origin_ports();
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let resolved = ResolvedAssembly::solve_with(
            &loaded.spec,
            &refs,
            &mech_ports,
            &SolidCraftAssemblySolver,
        )
        .map_err(invalid)?;
        let mech_meshes = mechanicals.solid_meshes(&resolved);
        let report = check_resolved_assembly_with_options(
            &loaded.spec,
            &resolved,
            &refs,
            &mech_meshes,
            AssemblyCheckOptions::default(),
        )
        .map_err(invalid)?;
        let remaining_net_name_mismatches = report
            .findings
            .iter()
            .filter(|f| f.code == "assembly.net_name_mismatch")
            .count();
        let assembly = loaded.spec.name.clone();
        let net_bridge_count = loaded.spec.net_bridges.len();
        let errors = report.errors().count();
        let warnings = report.warnings().count();
        self.persist_assembly_target(loaded)?;

        let reply = AssemblyBridgeNetReply {
            assembly,
            net_bridge: bridge,
            net_bridge_count,
            remaining_net_name_mismatches,
            errors,
            warnings,
        };
        Ok(serde_json::to_value(reply)?)
    }
}
