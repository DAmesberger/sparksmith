//! Multi-board parametric assembly, unified [`InterconnectModel`] abstraction,
//! first-class flex / rigid-flex substrates with 3D cylindrical folding, pure
//! 3D [`AssemblyMeshPart`] geometry generation, cross-board electrical
//! connectivity & ERC, 3D collision/clearance checks, unified BOM/cut-list
//! rollup, and mixed-board panelization bridge.
//!
//! Pure and wasm-compatible: operates on [`AssemblySpec`] and loaded
//! [`sparksmith_core::model::Project`]s with zero SolidCraft, filesystem, or UI
//! dependencies.
pub mod bom;
pub mod erc;
pub mod ffc;
pub mod flex;
pub mod harness;
pub mod interconnect;
pub mod mates;
pub mod mesh;
pub mod model;
pub mod panel;

pub use bom::{BomItemKind, UnifiedAssemblyBom, UnifiedBomLine, UnifiedBomRow, build_unified_bom};
pub use erc::{
    AssemblyCheckReport, AssemblyFinding, BoardNetMember, CrossBoardNet, FindingSeverity,
    NetDomain, check_assembly, classify_net_name,
};
pub use ffc::{FfcFoldTopology, FfcPinOrder, ResolvedFfc};
pub use flex::{
    bend_region_from_bend_line, build_flex_stiffener_meshes, effective_bend_regions,
    fold_mesh_part_on_flex_board, fold_point_on_flex_board, folded_board_aabb, validate_flex_board,
    validate_flex_board_with_stackup,
};
pub use harness::{ResolvedHarness, ResolvedWire};
pub use interconnect::{
    ElectricalPinEdge, InterconnectContext, InterconnectModel, ResolvedInterconnect,
    collect_assembly_mesh_parts, resolve_all_interconnects,
};
pub use mates::{Aabb3, ConnectorAnchor, ResolvedAssembly, ResolvedBoard, ResolvedMechanical};
pub use mesh::{
    AssemblyMaterialKind, AssemblyMeshPart, build_b2b_meshes, build_ffc_ribbon_meshes,
    build_wire_harness_meshes,
};
pub use model::{
    ASSEMBLY_FORMAT, ASSEMBLY_FORMAT_VERSION, AssemblyPanelDefaults, AssemblySpec, BoardEntry,
    BoardPlacement, BoardSourceRef, BoardSubstrate, BoardToBoardLink, ConductorKind, ContactSide,
    FfcCableType, FfcRibbonLink, FlexBendRegion, FlexStiffenerZone, FoldAxis, HarnessWire,
    Interconnect, LinkedMechanicalRef, MateConstraint, MechanicalSourceRef, PinMapMode,
    WireHarnessLink,
};
pub use panel::{generate_assembly_panel, suggest_assembly_panel};
