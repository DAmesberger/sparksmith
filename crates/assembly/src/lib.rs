//! Multi-board parametric assembly, FFC/FPC flat-flex & cable harness core,
//! cross-board electrical connectivity & ERC, 3D collision/clearance checks,
//! unified BOM/cut-list rollup, and mixed-board panelization bridge.
//!
//! Pure and wasm-compatible: operates on [`AssemblySpec`] and loaded
//! [`sparksmith_core::model::Project`]s with zero filesystem or UI dependencies.
pub mod bom;
pub mod erc;
pub mod ffc;
pub mod harness;
pub mod mates;
pub mod model;
pub mod panel;

pub use bom::{BomItemKind, UnifiedAssemblyBom, UnifiedBomLine, build_unified_bom};
pub use erc::{
    AssemblyCheckReport, AssemblyFinding, BoardNetMember, CrossBoardNet, FindingSeverity,
    NetDomain, check_assembly, classify_net_name,
};
pub use ffc::{FfcFoldTopology, FfcPinOrder, ResolvedFfc};
pub use harness::{ResolvedHarness, ResolvedWire};
pub use mates::{Aabb3, ConnectorAnchor, ResolvedAssembly, ResolvedBoard};
pub use model::{
    ASSEMBLY_SCHEMA_VERSION, AssemblyPanelDefaults, AssemblySpec, BoardEntry, BoardPlacement,
    BoardToBoardLink, ContactSide, FfcCableType, FfcRibbonLink, FoldAxis, HarnessWire,
    Interconnect, LinkedMechanicalRef, MateConstraint, PinMapMode, WireHarnessLink,
};
pub use panel::{generate_assembly_panel, suggest_assembly_panel};
