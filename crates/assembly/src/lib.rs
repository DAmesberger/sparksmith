//! Multi-board parametric assembly v1: port-centric [`AssemblySpec`], semantic
//! port compatibility engine, pluggable kinematic [`AssemblySolver`] boundary,
//! obstacle-aware per-conductor FFC/harness 3D mesh generation, unified
//! [`CrossBoardNetGraph`] (including intra-board Net Ties & cross-board
//! [`NetBridge`]s), mandatory 3D interconnect collision & port keepout ERC,
//! unified BOM/cut-list rollup, and mixed-board panelization bridge.
//!
//! Pure and wasm-compatible: operates on [`AssemblySpec`] and loaded
//! [`sparksmith_core::model::Project`]s with zero SolidCraft, filesystem, or UI
//! dependencies.
pub mod bom;
pub mod commands;
pub mod compat;
pub mod erc;
pub mod ffc;
pub mod flex;
pub mod harness;
pub mod interconnect;
pub mod interference;
pub mod mates;
pub mod mesh;
pub mod model;
pub mod panel;
pub mod solver;

pub use bom::{
    BomItemKind, UnifiedAssemblyBom, UnifiedBomLine, UnifiedBomRow, build_unified_bom,
    build_unified_bom_with_resolved, build_unified_bom_with_solver,
};
pub use commands::{
    AssemblyCommand, AssemblyCommandResult, ConnectionBuildSpec, DEFAULT_FFC_MIN_BEND_RADIUS_NM,
    DEFAULT_FFC_SLACK_NM, DEFAULT_FFC_THICKNESS_NM, DEFAULT_HARNESS_EXTRA_TERM_NM,
    SolvedCommandResult, apply_command, compatible_modes_for_pair, execute_command_with,
    parse_port_ref,
};
pub use compat::{
    CompatibilityIssue, CompatibilityMode, CompatibilityReport, DEFAULT_CONTACT_MATCH_TOLERANCE_MM,
    FfcPortParams, check_placed_port_compatibility, check_port_compatibility, is_coaxial_seated,
    keying_allows, match_contacts_by_geometry, seated_axial_offset_mm,
};
pub use erc::{
    AssemblyCheckOptions, AssemblyCheckReport, AssemblyErcReport, AssemblyFinding, BoardNetMember,
    CrossBoardNet, CrossBoardNetGraph, FindingSeverity, IntraBoardTieEdge, NetDomain,
    check_assembly, check_assembly_with_mechanical_meshes, check_assembly_with_options,
    check_assembly_with_solver, check_resolved_assembly,
    check_resolved_assembly_with_mechanical_meshes, check_resolved_assembly_with_options,
    classify_net_name,
};
pub use ffc::{FfcFoldTopology, FfcPinOrder, FlexInterconnectInput, ResolvedFfc};
pub use flex::{
    bend_region_from_bend_line, build_flex_stiffener_meshes, effective_bend_regions,
    fold_mesh_part_on_flex_board, fold_point_on_flex_board, folded_board_aabb, validate_flex_board,
    validate_flex_board_with_stackup,
};
pub use harness::{CableHarnessInput, ResolvedHarness, ResolvedWire};
pub use interconnect::{
    ElectricalPinEdge, InterconnectContext, InterconnectModel, InterconnectSweepSegment,
    ResolvedInterconnect, ResolvedInterconnectDetail, collect_assembly_mesh_parts,
    resolve_all_interconnects,
};
pub use interference::{
    FLUSH_TOL_MM, InterferenceHit, MATING_PLUG_FACE_OFFSET_MM, MatingPlugEnvelope,
    MechanicalSolidMesh, PreparedSolidMesh, derive_mating_plug_envelope, is_external_mating_port,
    shrink_aabb, triangle_intersects_aabb,
};
pub use mates::{Aabb3, ResolvedAssembly, ResolvedBoard, ResolvedMechanical, ResolvedPort};
pub use mesh::{
    AssemblyConductorRef, AssemblyMaterialKind, AssemblyMeshPart,
    build_direct_mate_contact_proxies, build_ffc_ribbon_meshes, build_wire_harness_meshes,
};
pub use model::{
    ASSEMBLY_FORMAT, ASSEMBLY_FORMAT_VERSION, AssemblyConnection, AssemblyMate,
    AssemblyPanelDefaults, AssemblySpec, BoardEntry, BoardSourceRef, BoardSubstrate, ConductorKind,
    FfcCableType, FlexBendRegion, FlexStiffenerZone, HarnessWire, LinkedMechanicalRef, MateKind,
    MechanicalSourceRef, NetBridge, NetBridgePurpose, PinMapMode, PortRef, TransformSpec,
};
pub use panel::{generate_assembly_panel, suggest_assembly_panel};
pub use solver::{
    AcyclicTreeSolver, AssemblySolveRequest, AssemblySolver, MateConflict, MateConflictKind,
    MateSolveError, SolvedAssemblyTransforms, SolverBody, SolverMateInput, SolverPortFrame,
};
pub use sparksmith_core::library::port::ContactSide;
