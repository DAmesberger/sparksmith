//! Stable wire names and classification of findings from every rule owner.
use super::{Severity, Stage};
use serde::{Deserialize, Serialize};
use std::{fmt, ops::Deref, str::FromStr};

macro_rules! declare_findings {
    ($($variant:ident => ($name:literal, $severity:ident, $blocks:expr, $group:literal)),+ $(,)?) => {
        /// A finding emitted by a rule in this build. Serialized as its original dotted name.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub enum FindingCode { $(#[serde(rename = $name)] $variant),+ }

        pub const KNOWN_CODES: &[&str] = &[$($name),+];
        impl FindingCode {
            pub const ALL: &[Self] = &[$(Self::$variant),+];
            pub const fn as_str(self) -> &'static str { match self { $(Self::$variant => $name),+ } }
            pub const fn group_title(self) -> &'static str { match self { $(Self::$variant => $group),+ } }
            pub const fn severity(self) -> Severity { match self { $(Self::$variant => Severity::$severity),+ } }
            /// The stage shared by all occurrences, if there is one. An
            /// occurrence can report its own stage (for example a required field).
            pub const fn blocks(self) -> Option<Stage> { match self { $(Self::$variant => $blocks),+ } }
        }
        impl FromStr for FindingCode {
            type Err = String;
            fn from_str(name: &str) -> Result<Self, String> {
                match name { $($name => Ok(Self::$variant)),+, _ => Err(format!("Unknown finding code {name}")) }
            }
        }
    }
}

impl Deref for FindingCode {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl fmt::Display for FindingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl PartialEq<&str> for FindingCode {
    fn eq(&self, name: &&str) -> bool {
        self.as_str() == *name
    }
}
impl PartialEq<FindingCode> for &str {
    fn eq(&self, code: &FindingCode) -> bool {
        *self == code.as_str()
    }
}

declare_findings! {
    AssemblyBothChanged => ("assembly.both_changed", Warning, None, "Both changed"),
    AssemblyCycle => ("assembly.cycle", Error, None, "Board and linked design in a loop"),
    AssemblyExtentCycle => ("assembly.extent_cycle", Warning, None, "Board and linked design in a loop through extents"),
    AssemblyMissing => ("assembly.missing", Warning, None, "Missing"),
    AssemblyNewer => ("assembly.newer", Warning, None, "Newer"),
    AssemblyOlderBoard => ("assembly.older_board", Warning, None, "Linked design holds an older board"),
    AssemblyReferenceInexact => ("assembly.reference_inexact", Warning, None, "Assembly references to check"),
    AssemblyReferenceLost => ("assembly.reference_lost", Warning, None, "Assembly references broken"),
    AssemblyStale => ("assembly.stale", Warning, None, "Stale"),
    AssemblyUnexportedFace => ("assembly.unexported_face", Warning, None, "Linked design uses faces not exported"),
    AssetMissing => ("asset.missing", Warning, None, "Attached copies not packed"),
    BindingDuplicateFootprintLineage => ("binding.duplicate_footprint_lineage", Error, Some(Stage::Publish), "Duplicate footprint lineage"),
    BindingFootprintCount => ("binding.footprint_count", Error, Some(Stage::Publish), "Footprint count"),
    BindingFootprintPackage => ("binding.footprint_package", Error, Some(Stage::Publish), "Footprint package"),
    BindingFootprintUnbound => ("binding.footprint_unbound", Warning, None, "Footprint not listed in a binding"),
    BindingMappingDuplicate => ("binding.mapping_duplicate", Error, Some(Stage::Publish), "Package terminals mapped twice"),
    BindingMappingMissing => ("binding.mapping_missing", ToDo, Some(Stage::Publish), "Unmapped package terminals"),
    BindingMappingRetained => ("binding.mapping_retained", Warning, None, "Mappings kept by position"),
    BindingMappingUnknown => ("binding.mapping_unknown", Error, Some(Stage::Publish), "Mapping unknown"),
    BindingUnavailableDuplicate => ("binding.unavailable_duplicate", Error, Some(Stage::Publish), "Unavailable duplicate"),
    BindingUnavailableRequired => ("binding.unavailable_required", Error, Some(Stage::Publish), "Unavailable required"),
    BindingUnavailableUnknown => ("binding.unavailable_unknown", Error, Some(Stage::Publish), "Unavailable unknown"),
    BlockRuleForbid => ("block.rule_forbid", Error, None, "Blueprint rules violated"),
    BlockRuleNote => ("block.rule_note", Warning, None, "Blueprint rule notes"),
    BlockRuleUnmet => ("block.rule_unmet", Error, None, "Blueprint rules not met"),
    BlockSlotUnbound => ("block.slot_unbound", Warning, None, "Blueprint slots unbound"),
    BoardAcuteCopper => ("board.acute_copper", Error, None, "Acute copper angles"),
    BoardAntennaRecessed => ("board.antenna_recessed", Warning, None, "RF antenna recessed inside board"),
    BoardBodyOffPads => ("board.body_off_pads", Warning, None, "Body leads off their pads"),
    BoardCheckLimit => ("board.check_limit", Error, None, "Board checks incomplete"),
    BoardClassLayer => ("board.class_layer", Warning, None, "Net classes naming layers that moved or are gone"),
    BoardClearance => ("board.clearance", Error, None, "Clearance"),
    BoardCopperSliver => ("board.copper_sliver", Warning, None, "Unfilled slivers"),
    BoardCourtyardClearance => ("board.courtyard_clearance", Error, None, "Courtyards too close"),
    BoardCourtyardOverlap => ("board.courtyard_overlap", Error, None, "Courtyards overlap"),
    BoardDrillNotMade => ("board.drill_not_made", Error, None, "Drills the fabricator does not make"),
    BoardDrillNotStated => ("board.drill_not_stated", Error, None, "Drills the fabricator does not state"),
    BoardDrillSize => ("board.drill_size", Error, None, "Holes too small to drill"),
    BoardEdgeClearance => ("board.edge_clearance", Error, None, "Too close to the board edge"),
    BoardFabChoiceFinish => ("board.fab_choice_finish", Error, None, "Fab option needs another finish"),
    BoardFabChoiceThickness => ("board.fab_choice_thickness", Error, None, "Fab option needs a thinner board"),
    BoardFiducialCopper => ("board.fiducial_copper", Error, None, "Copper in fiducial clear areas"),
    BoardFiducialSilk => ("board.fiducial_silk", Warning, None, "Silkscreen in fiducial clear areas"),
    BoardFiducialsSymmetric => ("board.fiducials_symmetric", Warning, None, "Symmetric fiducials"),
    BoardFiducialsTooFew => ("board.fiducials_too_few", Warning, None, "Too few fiducials"),
    BoardHoleClearance => ("board.hole_clearance", Error, None, "Too close to a mounting hole"),
    BoardHoleSpacing => ("board.hole_spacing", Error, None, "Board holes too close together"),
    BoardLegendEdge => ("board.legend_edge", Warning, None, "Legend text near the board edge"),
    BoardLegendOutside => ("board.legend_outside", Warning, None, "Legend text off the board"),
    BoardMaskColourNotOffered => ("board.mask_colour_not_offered", Error, None, "Solder mask colour not offered"),
    BoardMaskWeb => ("board.mask_web", Warning, None, "Solder mask webs too narrow"),
    BoardNpthAnnularRing => ("board.npth_annular_ring", Error, None, "Thin copper round unplated holes"),
    BoardOutsideOutline => ("board.outside_outline", Error, None, "Outside the board outline"),
    BoardOverlap => ("board.overlap", Error, None, "Copper of different nets touches"),
    BoardPadHoleClearance => ("board.pad_hole_clearance", Error, None, "Pad holes too close to copper"),
    BoardPadHoleSpacing => ("board.pad_hole_spacing", Error, None, "Pad holes too close to other holes"),
    BoardParamIdle => ("board.param_idle", Warning, None, "Board parameters that drive no edge"),
    BoardProfileLayers => ("board.profile_layers", Error, None, "Fab profile for another layer count"),
    BoardPthAnnularRing => ("board.pth_annular_ring", Error, None, "Thin plated-hole annular rings"),
    BoardReferenceInexact => ("board.reference_inexact", Error, None, "Dimension references to check"),
    BoardReferenceLost => ("board.reference_lost", Error, None, "Dimension references lost"),
    BoardShapeCurve => ("board.shape_curve", Warning, None, "Shape curve"),
    BoardShapeEdge => ("board.shape_edge", Warning, None, "Shape edge"),
    BoardShapeHole => ("board.shape_hole", Warning, None, "Shape hole"),
    BoardShapeInvalid => ("board.shape_invalid", Error, None, "Board outline not one board"),
    BoardShapeOpen => ("board.shape_open", Error, None, "Board outline not closed"),
    BoardShapeOutline => ("board.shape_outline", Warning, None, "Shape outline"),
    BoardShapeRange => ("board.shape_range", Warning, None, "Shape range"),
    BoardShapeUnsolved => ("board.shape_unsolved", Error, None, "Board shape does not solve"),
    BoardSilkOverPad => ("board.silk_over_pad", Warning, None, "Silkscreen over pads"),
    BoardSketchEdit => ("board.sketch_edit", Warning, None, "Sketch edit"),
    BoardTextHeight => ("board.text_height", Warning, None, "Small board text"),
    BoardTrackDangling => ("board.track_dangling", Error, None, "Track ends joining nothing"),
    BoardTrackWidth => ("board.track_width", Error, None, "Tracks under the minimum width"),
    BoardUnplaced => ("board.unplaced", ToDo, None, "Not placed"),
    BoardUnrouted => ("board.unrouted", Error, None, "Unrouted connections"),
    BoardViaAnnularRing => ("board.via_annular_ring", Error, None, "Thin via annular rings"),
    BoardViaAspectRatio => ("board.via_aspect_ratio", Error, None, "Via aspect ratio too high"),
    BoardViaClass => ("board.via_class", Error, None, "Vias or tracks the net class does not allow"),
    BoardViaDangling => ("board.via_dangling", Error, None, "Vias joining nothing"),
    BoardViaDrillClearance => ("board.via_drill_clearance", Error, None, "Via drills too close to copper"),
    BoardViaDrillSize => ("board.via_drill_size", Error, None, "Via drills too small"),
    BoardViaFillTold => ("board.via_fill_told", Warning, None, "Filled and open vias of one size"),
    BoardViaHoleSpacing => ("board.via_hole_spacing", Error, None, "Via drills too close together"),
    BoardViaInPadOpen => ("board.via_in_pad_open", Warning, None, "Open vias under solder paste"),
    BoardViaSpan => ("board.via_span", Error, None, "Invalid or disallowed via spans"),
    BoardMicroviaStack => ("board.microvia_stack", Error, None, "Stacked microvias exceed limit"),
    ComponentDesignatorPrefix => ("component.designator_prefix", Error, Some(Stage::Publish), "Designator prefix"),
    ComponentDuplicateBindingLineage => ("component.duplicate_binding_lineage", Error, Some(Stage::Publish), "Duplicate binding lineage"),
    ComponentDuplicateFieldLineage => ("component.duplicate_field_lineage", Error, Some(Stage::Publish), "Duplicate field lineage"),
    ComponentDuplicateSymbolLineage => ("component.duplicate_symbol_lineage", Error, Some(Stage::Publish), "Duplicate symbol lineage"),
    ComponentFieldDefaultInvalid => ("component.field_default_invalid", Error, Some(Stage::Publish), "Field default invalid"),
    ComponentMappingMissing => ("component.mapping_missing", Error, Some(Stage::Publish), "Unmapped terminals"),
    ComponentMappingUnknown => ("component.mapping_unknown", Error, Some(Stage::Publish), "Mapping unknown"),
    ComponentNoImplementation => ("component.no_implementation", Warning, None, "No physical implementation"),
    ComponentNoRepresentation => ("component.no_representation", Error, Some(Stage::Publish), "No representation"),
    ComponentPinMissing => ("component.pin_missing", Error, Some(Stage::Publish), "Terminals without a pin"),
    ComponentPinUnknown => ("component.pin_unknown", Error, Some(Stage::Publish), "Pin unknown"),
    ComponentTerminalCount => ("component.terminal_count", Error, Some(Stage::Publish), "Terminal count"),
    ComponentTerminalName => ("component.terminal_name", Error, Some(Stage::Publish), "Terminal name"),
    ComponentTextFieldUnknown => ("component.text_field_unknown", Error, Some(Stage::Publish), "Text field unknown"),
    ComponentValueTemplate => ("component.value_template", Error, Some(Stage::Publish), "Value template"),
    ConfigFunctionUnresolved => ("config.function_unresolved", Error, Some(Stage::ElectricallyResolved), "Pin functions not chosen"),
    ConfigPinOption => ("config.pin_option", Warning, None, "Invalid pin configuration"),
    ConfigRequirementUnmet => ("config.requirement_unmet", Error, Some(Stage::ElectricallyResolved), "Pin function requirements"),
    ConfigRuleNote => ("config.rule_note", Warning, None, "Pin rule notes"),
    ConfigRuleUnmet => ("config.rule_unmet", Error, Some(Stage::ElectricallyResolved), "Pin rules not met"),
    DefinitionBaseInvalid => ("definition.base_invalid", Error, Some(Stage::Publish), "Base invalid"),
    DefinitionBounds => ("definition.bounds", Error, Some(Stage::Publish), "Drafts too large"),
    DefinitionLocalIdInvalid => ("definition.local_id_invalid", Error, Some(Stage::Publish), "Local id invalid"),
    DefinitionLocalIdReused => ("definition.local_id_reused", Error, Some(Stage::Publish), "Local id reused"),
    DefinitionLocalIdUnallocated => ("definition.local_id_unallocated", Error, Some(Stage::Publish), "Local id unallocated"),
    DefinitionName => ("definition.name", Error, Some(Stage::Publish), "Names missing"),
    DefinitionNextLocalDecreased => ("definition.next_local_decreased", Error, Some(Stage::Publish), "Next local decreased"),
    DefinitionRevisionsExhausted => ("definition.revisions_exhausted", Error, Some(Stage::Publish), "Revisions exhausted"),
    DefinitionStaleBase => ("definition.stale_base", Error, Some(Stage::Publish), "Drafts of an older revision"),
    ErcBusMemberInvalid => ("erc.bus_member_invalid", Error, None, "Bus entries naming a member not on the bus"),
    ErcBusUnconnected => ("erc.bus_unconnected", Warning, None, "Buses with no connected members"),
    ErcBusWidthMismatch => ("erc.bus_width_mismatch", Error, None, "Bus widths do not match"),
    ErcDriverConflict => ("erc.driver_conflict", Error, None, "Drivers in conflict"),
    ErcFloatingOutputEnable => ("erc.floating_output_enable", Warning, None, "Floating output enable"),
    ErcGlobalLabelSingle => ("erc.global_label_single", Warning, None, "Global labels used once"),
    ErcHarnessMismatch => ("erc.harness_mismatch", Error, None, "Harnesses that do not match"),
    ErcHierarchyMismatch => ("erc.hierarchy_mismatch", Warning, None, "Sheet pins and labels that do not match"),
    ErcInputOnlyNet => ("erc.input_only_net", Warning, None, "Inputs without a driver"),
    ErcLabelConflict => ("erc.label_conflict", Warning, None, "Nets with conflicting labels"),
    ErcLabelUnconnected => ("erc.label_unconnected", Warning, None, "Labels without a wire"),
    ErcOpenDrainContention => ("erc.open_drain_contention", Error, None, "Open-drain contention"),
    ErcOpenSourceContention => ("erc.open_source_contention", Error, None, "Open-source contention"),
    ErcPowerOutputConflict => ("erc.power_output_conflict", Warning, None, "Power outputs in conflict"),
    ErcPowerPortUndriven => ("erc.power_port_undriven", Warning, None, "Power nets without a source"),
    ErcUncheckedTerminal => ("erc.unchecked_terminal", Info, None, "Terminals not checked"),
    ErcUndrivenPowerInput => ("erc.undriven_power_input", Warning, None, "Power inputs without a supply"),
    ErcWireEndFree => ("erc.wire_end_free", Warning, None, "Wire ends not connected"),
    FieldChoiceLabel => ("field.choice_label", Error, Some(Stage::Publish), "Choice label"),
    FieldDefaultInvalid => ("field.default_invalid", Error, Some(Stage::Publish), "Default invalid"),
    FieldRequiredStage => ("field.required_stage", Error, Some(Stage::Publish), "Required stage"),
    FieldValueType => ("field.value_type", Error, Some(Stage::Publish), "Value type"),
    FillBoardEdge => ("fill.board_edge", Error, None, "Fill copper off or near the board edge"),
    FillClearance => ("fill.clearance", Error, None, "Fill clearance"),
    FillClearanceUnlisted => ("fill.clearance_unlisted", Error, None, "Fill violations not listed"),
    FillEmpty => ("fill.empty", Warning, None, "Empty fills"),
    FillIslandUnconnected => ("fill.island_unconnected", Warning, None, "Unconnected fill islands"),
    FillNetMissing => ("fill.net_missing", Warning, None, "Fills on missing nets"),
    FillOverlap => ("fill.overlap", Error, None, "Fill copper on another net"),
    FillSpokesRemoved => ("fill.spokes_removed", Info, None, "Thermal spokes removed"),
    FillStale => ("fill.stale", Info, None, "Fills to refill"),
    FootprintAnchorMissing => ("footprint.anchor_missing", Error, Some(Stage::Publish), "Anchor missing"),
    FootprintApertureDuplicate => ("footprint.aperture_duplicate", Error, Some(Stage::Publish), "Aperture duplicate"),
    FootprintArray => ("footprint.array", Error, Some(Stage::Publish), "Array"),
    FootprintCourtyardMissing => ("footprint.courtyard_missing", Warning, None, "No courtyard"),
    FootprintCourtyardOpen => ("footprint.courtyard_open", Error, Some(Stage::Publish), "Courtyard open"),
    FootprintDrag => ("footprint.drag", Error, Some(Stage::Publish), "Drag"),
    FootprintEvaluatorRev => ("footprint.evaluator_rev", Error, Some(Stage::Publish), "Evaluator rev"),
    FootprintFlipped => ("footprint.flipped", Error, Some(Stage::Publish), "Flipped"),
    FootprintGraphic => ("footprint.graphic", Error, Some(Stage::Publish), "Graphic"),
    FootprintHoleKind => ("footprint.hole_kind", Error, Some(Stage::Publish), "Hole kind"),
    FootprintHoleOutsideLand => ("footprint.hole_outside_land", Error, Some(Stage::Publish), "Hole outside land"),
    FootprintHoleShape => ("footprint.hole_shape", Error, Some(Stage::Publish), "Hole shape"),
    FootprintHoleUnclassified => ("footprint.hole_unclassified", Error, Some(Stage::Publish), "Hole unclassified"),
    FootprintInternal => ("footprint.internal", Error, Some(Stage::Publish), "Internal"),
    FootprintKeepoutOpen => ("footprint.keepout_open", Error, Some(Stage::Publish), "Keepout open"),
    FootprintMaskWeb => ("footprint.mask_web", Warning, None, "Thin solder-mask webs"),
    FootprintOrientation => ("footprint.orientation", Error, Some(Stage::Publish), "Orientation"),
    FootprintOverConstrained => ("footprint.over_constrained", Error, Some(Stage::Publish), "Sketch over-constrained"),
    FootprintOverrideOrphaned => ("footprint.override_orphaned", Error, Some(Stage::Publish), "Override orphaned"),
    FootprintPadCount => ("footprint.pad_count", Error, Some(Stage::Publish), "Pad count"),
    FootprintPadNumber => ("footprint.pad_number", Error, Some(Stage::Publish), "Pad number"),
    FootprintPadOutsideCourtyard => ("footprint.pad_outside_courtyard", Warning, None, "Pads outside the courtyard"),
    FootprintPadOverlap => ("footprint.pad_overlap", Error, Some(Stage::Publish), "Overlapping pads of different terminals"),
    FootprintPadShape => ("footprint.pad_shape", Error, Some(Stage::Publish), "Pad shape"),
    FootprintPadShapeUnclassified => ("footprint.pad_shape_unclassified", Error, Some(Stage::Publish), "Pad shape unclassified"),
    FootprintPadSide => ("footprint.pad_side", Error, Some(Stage::Publish), "Pad side"),
    FootprintPadSize => ("footprint.pad_size", Error, Some(Stage::Publish), "Pad size"),
    FootprintPadTerminalUnknown => ("footprint.pad_terminal_unknown", Error, Some(Stage::Publish), "Pads landing unknown terminals"),
    FootprintParamDuplicate => ("footprint.param_duplicate", Error, Some(Stage::Publish), "Param duplicate"),
    FootprintParamExpr => ("footprint.param_expr", Error, Some(Stage::Publish), "Parameter expressions"),
    FootprintParamName => ("footprint.param_name", Error, Some(Stage::Publish), "Param name"),
    FootprintParamReserved => ("footprint.param_reserved", Error, Some(Stage::Publish), "Param reserved"),
    FootprintMaskOpeningEmpty => ("footprint.mask_opening_empty", Error, Some(Stage::Publish), "Empty solder mask opening"),
    FootprintMaskWindowShape => ("footprint.mask_window_shape", Error, Some(Stage::Publish), "Mask window shape"),
    FootprintPasteWindow => ("footprint.paste_window", Error, Some(Stage::Publish), "Paste window"),
    FootprintPasteWindowOutsidePad => ("footprint.paste_window_outside_pad", Error, Some(Stage::Publish), "Paste window outside pad"),
    FootprintPasteWindowShape => ("footprint.paste_window_shape", Error, Some(Stage::Publish), "Paste window shape"),
    FootprintPolarityMarkerUnknown => ("footprint.polarity_marker_unknown", Error, Some(Stage::Publish), "Polarity marker unknown"),
    FootprintPolarityMissing => ("footprint.polarity_missing", Warning, None, "No pin-1 marking"),
    FootprintPolarityPadUnknown => ("footprint.polarity_pad_unknown", Error, Some(Stage::Publish), "Polarity pad unknown"),
    FootprintSilkOverPad => ("footprint.silk_over_pad", Warning, None, "Silkscreen over pads"),
    FootprintSilkWidth => ("footprint.silk_width", Warning, None, "Thin silkscreen lines"),
    FootprintSketchEdit => ("footprint.sketch_edit", Error, Some(Stage::Publish), "Sketch edit"),
    FootprintSketchUnsupported => ("footprint.sketch_unsupported", Error, Some(Stage::Publish), "Sketch unsupported"),
    FootprintSolveFailed => ("footprint.solve_failed", Error, Some(Stage::Publish), "Sketch does not solve"),
    FootprintSourcePadUnknown => ("footprint.source_pad_unknown", Error, Some(Stage::Publish), "Source pad unknown"),
    FootprintTerminalForbidden => ("footprint.terminal_forbidden", Error, Some(Stage::Publish), "Pads that cannot land a terminal"),
    FootprintTerminalRequired => ("footprint.terminal_required", Error, Some(Stage::Publish), "Pads without a package terminal"),
    FootprintTerminalWithoutPad => ("footprint.terminal_without_pad", Error, Some(Stage::Publish), "Package terminals without a pad"),
    FootprintTextHeight => ("footprint.text_height", Warning, None, "Small silkscreen text"),
    FootprintTooLarge => ("footprint.too_large", Error, Some(Stage::Publish), "Too large"),
    FootprintUnderConstrained => ("footprint.under_constrained", Warning, None, "Under constrained"),
    FootprintUnresolvedKey => ("footprint.unresolved_key", Warning, None, "Unresolved key"),
    FunctionCombination => ("function.combination", Error, Some(Stage::Publish), "Combination"),
    FunctionConstraintKey => ("function.constraint_key", Error, Some(Stage::Publish), "Constraint key"),
    FunctionCount => ("function.count", Error, Some(Stage::Publish), "Count"),
    FunctionDefaultConflict => ("function.default_conflict", Error, Some(Stage::Publish), "Default conflict"),
    FunctionDesignDefault => ("function.design_default", Error, Some(Stage::Publish), "Design default"),
    FunctionDriveUnspecified => ("function.drive_unspecified", Warning, None, "Unspecified output drive"),
    FunctionGpio => ("function.gpio", Error, Some(Stage::Publish), "Gpio"),
    FunctionLabel => ("function.label", Error, Some(Stage::Publish), "Label"),
    FunctionMux => ("function.mux", Error, Some(Stage::Publish), "Mux"),
    FunctionMuxTable => ("function.mux_table", Error, Some(Stage::Publish), "Mux table"),
    FunctionOutputEnable => ("function.output_enable", Error, Some(Stage::Publish), "Output enable"),
    FunctionPinOption => ("function.pin_option", Error, Some(Stage::Publish), "Pin option"),
    FunctionResourceUnknown => ("function.resource_unknown", Error, Some(Stage::Publish), "Resource unknown"),
    GraphicDegenerate => ("graphic.degenerate", Error, Some(Stage::Publish), "Degenerate"),
    GraphicFillBody => ("graphic.fill_body", Error, Some(Stage::Publish), "Fill body"),
    GraphicFillOpen => ("graphic.fill_open", Error, Some(Stage::Publish), "Fill open"),
    GraphicInvisible => ("graphic.invisible", Error, Some(Stage::Publish), "Invisible"),
    GraphicPolygonSelfIntersecting => ("graphic.polygon_self_intersecting", Error, Some(Stage::Publish), "Polygon self intersecting"),
    GraphicRadiusTooLarge => ("graphic.radius_too_large", Error, Some(Stage::Publish), "Radius too large"),
    ImpedanceMismatch => ("impedance.mismatch", Error, None, "Impedance off target"),
    ImpedanceNoTolerance => ("impedance.no_tolerance", Warning, None, "Impedance targets without a tolerance"),
    ImpedanceUncoupled => ("impedance.uncoupled", Warning, None, "Pair lengths excluded from the impedance check"),
    ImportBoardJoinsNets => ("import.board_joins_nets", Warning, None, "Nets the imported board joined"),
    ImportBoardSplitsNet => ("import.board_splits_net", Warning, None, "Nets the imported board split"),
    InstanceCheckFailed => ("instance.check_failed", Error, None, "Instances that cannot be checked"),
    InstanceFieldRequired => ("instance.field_required", Error, None, "Required values missing"),
    InstanceNoConnectConnected => ("instance.no_connect_connected", Error, Some(Stage::ElectricallyResolved), "No-connect pins connected"),
    InstanceNoPhysicalChoice => ("instance.no_physical_choice", Error, Some(Stage::BoardPlaceable), "No footprint chosen"),
    InstanceRequiredTerminalNoConnect => ("instance.required_terminal_no_connect", Error, Some(Stage::ElectricallyResolved), "Power inputs marked no-connect"),
    InstanceTerminalUnaccounted => ("instance.terminal_unaccounted", Error, Some(Stage::ElectricallyResolved), "Unconnected terminals"),
    InstanceUnitUnplaced => ("instance.unit_unplaced", Error, Some(Stage::ElectricallyResolved), "Units not placed"),
    InstanceUnmappedPad => ("instance.unmapped_pad", Warning, None, "Pins added by import for unmapped pads"),
    InterfaceDatumInexact => ("interface.datum_inexact", Warning, None, "Exported datums to check"),
    InterfaceDatumLost => ("interface.datum_lost", Warning, None, "Exported datums lost"),
    InterfaceUnpublished => ("interface.unpublished", Warning, None, "Unpublished"),
    KeepoutFill => ("keepout.fill", Error, None, "Fills in keepouts"),
    KeepoutPad => ("keepout.pad", Error, None, "Pads in keepouts"),
    KeepoutTrack => ("keepout.track", Error, None, "Tracks in keepouts"),
    KeepoutVia => ("keepout.via", Error, None, "Vias in keepouts"),
    LayoutDimension => ("layout.dimension", Warning, None, "Dimension"),
    LayoutDimensionConflict => ("layout.dimension_conflict", Warning, None, "Dimension conflict"),
    LengthMismatch => ("length.mismatch", Error, None, "Length mismatch"),
    LibraryAdvisory => ("library.advisory", Warning, None, "Library advisories"),
    LibrarySourceModified => ("library.source_modified", Warning, None, "Library sources changed"),
    LibraryUpdateAvailable => ("library.update_available", Info, None, "Library updates"),
    LibraryYanked => ("library.yanked", Error, None, "Yanked library parts"),
    MarkingArtwork => ("marking.artwork", Error, Some(Stage::Publish), "Artwork"),
    MarkingDoesNotFit => ("marking.does_not_fit", Info, None, "Markings that do not fit"),
    MarkingOverlap => ("marking.overlap", Info, None, "Marking items that overlap"),
    MarkingTemplate => ("marking.template", Error, Some(Stage::Publish), "Template"),
    MarkingUnrepresentable => ("marking.unrepresentable", Info, None, "Markings that cannot be drawn"),
    ModelAsset => ("model.asset", Error, Some(Stage::Publish), "Asset"),
    ModelBodyUnmapped => ("model.body_unmapped", Error, Some(Stage::Publish), "Body unmapped"),
    ModelBounds => ("model.bounds", Warning, None, "Bounds"),
    ModelLeads => ("model.leads", Warning, None, "Leads"),
    ModelLicence => ("model.licence", Warning, None, "Licence"),
    PackageBodyBelowBoard => ("package.body_below_board", Warning, None, "Body below the board"),
    PackageChipTerminals => ("package.chip_terminals", Error, Some(Stage::Publish), "Chip terminals"),
    PackageDatum => ("package.datum", Error, Some(Stage::Publish), "Datum"),
    PackageDesignation => ("package.designation", Error, Some(Stage::Publish), "Designation"),
    PackageEnvelope => ("package.envelope", Error, Some(Stage::Publish), "Envelope"),
    PackageLeadOffLand => ("package.lead_off_land", Warning, None, "Leads off their lands"),
    PackageLeadUnseated => ("package.lead_unseated", Warning, None, "Leads off the seating plane"),
    PackageLeads => ("package.leads", Error, Some(Stage::Publish), "Leads"),
    PackagePort => ("package.port", Error, Some(Stage::Publish), "Mating Port"),
    PackageTerminalCount => ("package.terminal_count", Error, Some(Stage::Publish), "Terminal count"),
    PackageTerminalsUnmatched => ("package.terminals_unmatched", Warning, None, "Package terminals not matched by number"),
    PackageRowAlias => ("package_row.alias", Error, Some(Stage::Publish), "Alias"),
    PackageRowGenerator => ("package_row.generator", Error, Some(Stage::Publish), "Generator"),
    PackageRowProvenance => ("package_row.provenance", Error, Some(Stage::Publish), "Provenance"),
    PairGap => ("pair.gap", Error, None, "Pair gap"),
    PairSkew => ("pair.skew", Error, None, "Pair skew"),
    PairUncoupled => ("pair.uncoupled", Error, None, "Pairs running uncoupled"),
    PartBindingMismatch => ("part.binding_mismatch", Warning, None, "Part for another footprint"),
    PartBindingUnlisted => ("part.binding_unlisted", Error, Some(Stage::Publish), "Binding unlisted"),
    PartComponentMismatch => ("part.component_mismatch", Warning, None, "Part for another component"),
    PartHash => ("part.hash", Error, Some(Stage::Publish), "Hash"),
    PartIdentity => ("part.identity", Error, Some(Stage::Publish), "Part identity"),
    PartLink => ("part.link", Error, Some(Stage::Publish), "Link"),
    PartNewerComponent => ("part.newer_component", Warning, None, "Part for a newer revision"),
    PartOfferText => ("part.offer_text", Error, Some(Stage::Publish), "Offer text"),
    PartProvenanceBasis => ("part.provenance_basis", Error, Some(Stage::Publish), "Provenance basis"),
    PartReferenceText => ("part.reference_text", Error, Some(Stage::Publish), "Reference text"),
    PartSpecDuplicate => ("part.spec_duplicate", Error, Some(Stage::Publish), "Spec duplicate"),
    PartSpecField => ("part.spec_field", Error, Some(Stage::Publish), "Spec field"),
    PartSpecFieldMismatch => ("part.spec_field_mismatch", Warning, None, "Rating of another field"),
    PartSpecMeaning => ("part.spec_meaning", Error, Some(Stage::Publish), "Spec meaning"),
    PartSpecMismatch => ("part.spec_mismatch", Warning, None, "Rating does not meet the value"),
    PartSpecUncomparable => ("part.spec_uncomparable", Warning, None, "Rating cannot be compared"),
    PartSpecUnrated => ("part.spec_unrated", Warning, None, "Value the Part does not rate"),
    PartSpecValue => ("part.spec_value", Error, Some(Stage::Publish), "Spec value"),
    PartStaleComponent => ("part.stale_component", Warning, None, "Part for an older revision"),
    PartFileModel => ("part_file.model", Error, Some(Stage::Publish), "Part file is not a SolidCraft design"),
    PartFileValues => ("part_file.values", Error, Some(Stage::Publish), "Part file values"),
    PinoutSplitTerminal => ("pinout.split_terminal", Error, Some(Stage::Publish), "Split terminal"),
    PinoutUncertain => ("pinout.uncertain", Error, Some(Stage::Publish), "Uncertain imported pins"),
    PinoutUnreviewed => ("pinout.unreviewed", Warning, None, "Unreviewed imported pins"),
    PurchasingNoPart => ("purchasing.no_part", ToDo, None, "No Part chosen"),
    QuantityKindDefaultUnit => ("quantity_kind.default_unit", Error, Some(Stage::Publish), "Default unit"),
    QuantityKindUnits => ("quantity_kind.units", Error, Some(Stage::Publish), "Units"),
    ReferenceMissing => ("reference.missing", Warning, None, "Missing from the project library"),
    ReferenceOwnerMismatch => ("reference.owner_mismatch", Error, Some(Stage::Publish), "Owned by another component"),
    ReferencePlaneGap => ("reference_plane.gap", Error, None, "Trace over reference plane gap"),
    ReferencePlaneSplit => ("reference_plane.split", Error, None, "Trace crosses reference plane split"),
    ResourceKind => ("resource.kind", Error, Some(Stage::Publish), "Kind"),
    ResourceLabel => ("resource.label", Error, Some(Stage::Publish), "Label"),
    ResourceRoleCapacity => ("resource.role_capacity", Error, Some(Stage::Publish), "Role capacity"),
    ResourceRoleCount => ("resource.role_count", Error, Some(Stage::Publish), "Role count"),
    ResourceRoleLabel => ("resource.role_label", Error, Some(Stage::Publish), "Role label"),
    ResourceSignal => ("resource.signal", Error, Some(Stage::Publish), "Signal"),
    RuleBounds => ("rule.bounds", Error, Some(Stage::Publish), "Bounds"),
    RuleBudget => ("rule.budget", Error, None, "Budget"),
    RuleDefaultConflict => ("rule.default_conflict", Error, Some(Stage::Publish), "Default conflict"),
    RuleReference => ("rule.reference", Error, Some(Stage::Publish), "Reference"),
    RuleRuntime => ("rule.runtime", Error, None, "Runtime"),
    RuleScript => ("rule.script", Error, None, "Script"),
    SymbolFieldMissing => ("symbol.field_missing", Warning, None, "No designator text"),
    SymbolGridSheet => ("symbol.grid_sheet", Warning, None, "Symbol grid"),
    SymbolPinDuplicate => ("symbol.pin_duplicate", Error, Some(Stage::Publish), "Pin duplicate"),
    SymbolPinOffGrid => ("symbol.pin_off_grid", Warning, None, "Pins off the grid"),
    SymbolUnitCount => ("symbol.unit_count", Error, Some(Stage::Publish), "Unit count"),
    SymbolUnitEmpty => ("symbol.unit_empty", Error, Some(Stage::Publish), "Unit empty"),
    SymbolUnitLabel => ("symbol.unit_label", Error, Some(Stage::Publish), "Unit label"),
    TextContentKind => ("text.content_kind", Error, Some(Stage::Publish), "Content kind"),
    TextEmpty => ("text.empty", Error, Some(Stage::Publish), "Empty"),
    TextTooLong => ("text.too_long", Error, Some(Stage::Publish), "Too long"),
    TieAssembly => ("tie.assembly", Error, Some(Stage::Publish), "Tie assembly"),
    TieBody => ("tie.body", Error, Some(Stage::Publish), "Tie body"),
    TieBridge => ("tie.bridge", Error, Some(Stage::Publish), "Tie bridge"),
    TieBridgeContact => ("tie.bridge_contact", Error, None, "Copper touching a tie bridge"),
    TieBridgeLands => ("tie.bridge_lands", Error, Some(Stage::Publish), "Bridge lands"),
    TieCurrentExceeded => ("tie.current_exceeded", Error, None, "Tie current above capacity"),
    TieCurrentUnchecked => ("tie.current_unchecked", Info, None, "Tie current unchecked"),
    TieEnds => ("tie.ends", Error, Some(Stage::Publish), "Tie terminals"),
    TieKelvinOffAnchor => ("tie.kelvin_off_anchor", Error, None, "Kelvin contacts off the anchor"),
    TieLoop => ("tie.loop", Warning, None, "Loops through ties"),
    TieOtherBridge => ("tie.other_bridge", Info, None, "Parts spanning a star ground"),
    TiePackage => ("tie.package", Error, Some(Stage::Publish), "Tie package"),
    TieSameNet => ("tie.same_net", Error, None, "Tie ends on the same net"),
    TieSecondJoin => ("tie.second_join", Error, None, "Extra copper joins"),
    TieStarPoints => ("tie.star_points", Error, None, "Extra star-ground joins"),
    TieUnownedBridge => ("tie.unowned_bridge", Error, Some(Stage::Publish), "Bridge on an ordinary part"),
    VariantSubstituteUnfit => ("variant.substitute_unfit", Error, None, "Variant parts that no longer fit"),
    VariantSubstituteUnmet => ("variant.substitute_unmet", Warning, None, "Variant parts that miss a requirement"),
    VariantSubstituteUnreviewed => ("variant.substitute_unreviewed", Warning, None, "Variant parts not reviewed as equivalent"),
    FootprintOwnedCurve => ("footprint.owned_curve", Error, Some(Stage::Publish), "Owned curve"),
    FootprintDatum => ("footprint.datum", Error, Some(Stage::Publish), "Datum"),
    LayoutDimensionLimit => ("layout.dimension_limit", Warning, None, "Dimension limit"),
    BoardInternal => ("board.internal", Warning, None, "Internal"),
}

/// Classification of a [`FindingCode`] for layout/autorouting DRC gates.
///
/// Exhaustively matched in [`FindingCode::drc_gate_class`] so every newly
/// added finding code forces a compile-time decision instead of drifting
/// across hand-written string lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrcGateClass {
    /// Core copper, clearance, keepout, via, and hole DRC findings gated by
    /// autoroute, repair, fanout, polish, tune, and copper-impact passes.
    RoutingGate,
    /// Additional signal-integrity and copper-quality findings gated by
    /// polish/gloss (with [`FindingCode::PairGap`] also gated by pair tuning).
    PolishQuality,
    /// Connectivity finding tracked by copper-impact diffs alongside
    /// [`Self::RoutingGate`] and [`FindingCode::BoardViaDangling`].
    CopperImpactOnly,
    /// Not a layout routing DRC gate finding.
    Other,
}

impl FindingCode {
    /// Exhaustive classification of every [`FindingCode`] for routing DRC gates.
    pub const fn drc_gate_class(self) -> DrcGateClass {
        match self {
            // Core copper, clearance, outline, keepout, via, and hole DRC gates.
            Self::BoardClearance
            | Self::BoardOverlap
            | Self::BoardOutsideOutline
            | Self::BoardEdgeClearance
            | Self::KeepoutTrack
            | Self::KeepoutVia
            | Self::BoardViaClass
            | Self::BoardClassLayer
            | Self::BoardHoleClearance
            | Self::BoardHoleSpacing
            | Self::BoardPadHoleClearance
            | Self::BoardPadHoleSpacing
            | Self::BoardViaDrillSize
            | Self::BoardViaAnnularRing
            | Self::BoardViaDrillClearance
            | Self::BoardViaHoleSpacing
            | Self::BoardViaAspectRatio
            | Self::BoardViaInPadOpen
            | Self::BoardViaSpan
            | Self::BoardMicroviaStack => DrcGateClass::RoutingGate,

            // Polish / gloss quality and signal-integrity gates.
            Self::BoardViaDangling
            | Self::BoardTrackDangling
            | Self::BoardAcuteCopper
            | Self::ReferencePlaneSplit
            | Self::ReferencePlaneGap
            | Self::ImpedanceMismatch
            | Self::LengthMismatch
            | Self::PairUncoupled
            | Self::PairGap
            | Self::PairSkew => DrcGateClass::PolishQuality,

            // Tracked in copper-impact diffs only.
            Self::BoardUnrouted => DrcGateClass::CopperImpactOnly,

            // All other diagnostics (schematic/ERC/library/assembly/silkscreen/etc.).
            Self::AssemblyBothChanged
            | Self::AssemblyCycle
            | Self::AssemblyExtentCycle
            | Self::AssemblyMissing
            | Self::AssemblyNewer
            | Self::AssemblyOlderBoard
            | Self::AssemblyReferenceInexact
            | Self::AssemblyReferenceLost
            | Self::AssemblyStale
            | Self::AssemblyUnexportedFace
            | Self::AssetMissing
            | Self::BindingDuplicateFootprintLineage
            | Self::BindingFootprintCount
            | Self::BindingFootprintPackage
            | Self::BindingFootprintUnbound
            | Self::BindingMappingDuplicate
            | Self::BindingMappingMissing
            | Self::BindingMappingRetained
            | Self::BindingMappingUnknown
            | Self::BindingUnavailableDuplicate
            | Self::BindingUnavailableRequired
            | Self::BindingUnavailableUnknown
            | Self::BlockRuleForbid
            | Self::BlockRuleNote
            | Self::BlockRuleUnmet
            | Self::BlockSlotUnbound
            | Self::BoardAntennaRecessed
            | Self::BoardBodyOffPads
            | Self::BoardCheckLimit
            | Self::BoardCopperSliver
            | Self::BoardCourtyardClearance
            | Self::BoardCourtyardOverlap
            | Self::BoardDrillNotMade
            | Self::BoardDrillNotStated
            | Self::BoardDrillSize
            | Self::BoardFabChoiceFinish
            | Self::BoardFabChoiceThickness
            | Self::BoardFiducialCopper
            | Self::BoardFiducialSilk
            | Self::BoardFiducialsSymmetric
            | Self::BoardFiducialsTooFew
            | Self::BoardInternal
            | Self::BoardLegendEdge
            | Self::BoardLegendOutside
            | Self::BoardMaskColourNotOffered
            | Self::BoardMaskWeb
            | Self::BoardNpthAnnularRing
            | Self::BoardParamIdle
            | Self::BoardProfileLayers
            | Self::BoardPthAnnularRing
            | Self::BoardReferenceInexact
            | Self::BoardReferenceLost
            | Self::BoardShapeCurve
            | Self::BoardShapeEdge
            | Self::BoardShapeHole
            | Self::BoardShapeInvalid
            | Self::BoardShapeOpen
            | Self::BoardShapeOutline
            | Self::BoardShapeRange
            | Self::BoardShapeUnsolved
            | Self::BoardSilkOverPad
            | Self::BoardSketchEdit
            | Self::BoardTextHeight
            | Self::BoardTrackWidth
            | Self::BoardUnplaced
            | Self::BoardViaFillTold
            | Self::ComponentDesignatorPrefix
            | Self::ComponentDuplicateBindingLineage
            | Self::ComponentDuplicateFieldLineage
            | Self::ComponentDuplicateSymbolLineage
            | Self::ComponentFieldDefaultInvalid
            | Self::ComponentMappingMissing
            | Self::ComponentMappingUnknown
            | Self::ComponentNoImplementation
            | Self::ComponentNoRepresentation
            | Self::ComponentPinMissing
            | Self::ComponentPinUnknown
            | Self::ComponentTerminalCount
            | Self::ComponentTerminalName
            | Self::ComponentTextFieldUnknown
            | Self::ComponentValueTemplate
            | Self::ConfigFunctionUnresolved
            | Self::ConfigPinOption
            | Self::ConfigRequirementUnmet
            | Self::ConfigRuleNote
            | Self::ConfigRuleUnmet
            | Self::DefinitionBaseInvalid
            | Self::DefinitionBounds
            | Self::DefinitionLocalIdInvalid
            | Self::DefinitionLocalIdReused
            | Self::DefinitionLocalIdUnallocated
            | Self::DefinitionName
            | Self::DefinitionNextLocalDecreased
            | Self::DefinitionRevisionsExhausted
            | Self::DefinitionStaleBase
            | Self::ErcBusMemberInvalid
            | Self::ErcBusUnconnected
            | Self::ErcBusWidthMismatch
            | Self::ErcDriverConflict
            | Self::ErcFloatingOutputEnable
            | Self::ErcGlobalLabelSingle
            | Self::ErcHarnessMismatch
            | Self::ErcHierarchyMismatch
            | Self::ErcInputOnlyNet
            | Self::ErcLabelConflict
            | Self::ErcLabelUnconnected
            | Self::ErcOpenDrainContention
            | Self::ErcOpenSourceContention
            | Self::ErcPowerOutputConflict
            | Self::ErcPowerPortUndriven
            | Self::ErcUncheckedTerminal
            | Self::ErcUndrivenPowerInput
            | Self::ErcWireEndFree
            | Self::FieldChoiceLabel
            | Self::FieldDefaultInvalid
            | Self::FieldRequiredStage
            | Self::FieldValueType
            | Self::FillBoardEdge
            | Self::FillClearance
            | Self::FillClearanceUnlisted
            | Self::FillEmpty
            | Self::FillIslandUnconnected
            | Self::FillNetMissing
            | Self::FillOverlap
            | Self::FillSpokesRemoved
            | Self::FillStale
            | Self::FootprintAnchorMissing
            | Self::FootprintApertureDuplicate
            | Self::FootprintArray
            | Self::FootprintCourtyardMissing
            | Self::FootprintCourtyardOpen
            | Self::FootprintDatum
            | Self::FootprintDrag
            | Self::FootprintEvaluatorRev
            | Self::FootprintFlipped
            | Self::FootprintGraphic
            | Self::FootprintHoleKind
            | Self::FootprintHoleOutsideLand
            | Self::FootprintHoleShape
            | Self::FootprintHoleUnclassified
            | Self::FootprintInternal
            | Self::FootprintKeepoutOpen
            | Self::FootprintMaskWeb
            | Self::FootprintOrientation
            | Self::FootprintOverConstrained
            | Self::FootprintOverrideOrphaned
            | Self::FootprintOwnedCurve
            | Self::FootprintPadCount
            | Self::FootprintPadNumber
            | Self::FootprintPadOutsideCourtyard
            | Self::FootprintPadOverlap
            | Self::FootprintPadShape
            | Self::FootprintPadShapeUnclassified
            | Self::FootprintPadSide
            | Self::FootprintPadSize
            | Self::FootprintPadTerminalUnknown
            | Self::FootprintParamDuplicate
            | Self::FootprintParamExpr
            | Self::FootprintParamName
            | Self::FootprintParamReserved
            | Self::FootprintMaskOpeningEmpty
            | Self::FootprintMaskWindowShape
            | Self::FootprintPasteWindow
            | Self::FootprintPasteWindowOutsidePad
            | Self::FootprintPasteWindowShape
            | Self::FootprintPolarityMarkerUnknown
            | Self::FootprintPolarityMissing
            | Self::FootprintPolarityPadUnknown
            | Self::FootprintSilkOverPad
            | Self::FootprintSilkWidth
            | Self::FootprintSketchEdit
            | Self::FootprintSketchUnsupported
            | Self::FootprintSolveFailed
            | Self::FootprintSourcePadUnknown
            | Self::FootprintTerminalForbidden
            | Self::FootprintTerminalRequired
            | Self::FootprintTerminalWithoutPad
            | Self::FootprintTextHeight
            | Self::FootprintTooLarge
            | Self::FootprintUnderConstrained
            | Self::FootprintUnresolvedKey
            | Self::FunctionCombination
            | Self::FunctionConstraintKey
            | Self::FunctionCount
            | Self::FunctionDefaultConflict
            | Self::FunctionDesignDefault
            | Self::FunctionDriveUnspecified
            | Self::FunctionGpio
            | Self::FunctionLabel
            | Self::FunctionMux
            | Self::FunctionMuxTable
            | Self::FunctionOutputEnable
            | Self::FunctionPinOption
            | Self::FunctionResourceUnknown
            | Self::GraphicDegenerate
            | Self::GraphicFillBody
            | Self::GraphicFillOpen
            | Self::GraphicInvisible
            | Self::GraphicPolygonSelfIntersecting
            | Self::GraphicRadiusTooLarge
            | Self::ImpedanceNoTolerance
            | Self::ImpedanceUncoupled
            | Self::ImportBoardJoinsNets
            | Self::ImportBoardSplitsNet
            | Self::InstanceCheckFailed
            | Self::InstanceFieldRequired
            | Self::InstanceNoConnectConnected
            | Self::InstanceNoPhysicalChoice
            | Self::InstanceRequiredTerminalNoConnect
            | Self::InstanceTerminalUnaccounted
            | Self::InstanceUnitUnplaced
            | Self::InstanceUnmappedPad
            | Self::InterfaceDatumInexact
            | Self::InterfaceDatumLost
            | Self::InterfaceUnpublished
            | Self::KeepoutFill
            | Self::KeepoutPad
            | Self::LayoutDimension
            | Self::LayoutDimensionConflict
            | Self::LayoutDimensionLimit
            | Self::LibraryAdvisory
            | Self::LibrarySourceModified
            | Self::LibraryUpdateAvailable
            | Self::LibraryYanked
            | Self::MarkingArtwork
            | Self::MarkingDoesNotFit
            | Self::MarkingOverlap
            | Self::MarkingTemplate
            | Self::MarkingUnrepresentable
            | Self::ModelAsset
            | Self::ModelBodyUnmapped
            | Self::ModelBounds
            | Self::ModelLeads
            | Self::ModelLicence
            | Self::PackageBodyBelowBoard
            | Self::PackageChipTerminals
            | Self::PackageDatum
            | Self::PackageDesignation
            | Self::PackageEnvelope
            | Self::PackageLeadOffLand
            | Self::PackageLeadUnseated
            | Self::PackageLeads
            | Self::PackagePort
            | Self::PackageTerminalCount
            | Self::PackageTerminalsUnmatched
            | Self::PackageRowAlias
            | Self::PackageRowGenerator
            | Self::PackageRowProvenance
            | Self::PartBindingMismatch
            | Self::PartBindingUnlisted
            | Self::PartComponentMismatch
            | Self::PartHash
            | Self::PartIdentity
            | Self::PartLink
            | Self::PartNewerComponent
            | Self::PartOfferText
            | Self::PartProvenanceBasis
            | Self::PartReferenceText
            | Self::PartSpecDuplicate
            | Self::PartSpecField
            | Self::PartSpecFieldMismatch
            | Self::PartSpecMeaning
            | Self::PartSpecMismatch
            | Self::PartSpecUncomparable
            | Self::PartSpecUnrated
            | Self::PartSpecValue
            | Self::PartStaleComponent
            | Self::PartFileModel
            | Self::PartFileValues
            | Self::PinoutSplitTerminal
            | Self::PinoutUncertain
            | Self::PinoutUnreviewed
            | Self::PurchasingNoPart
            | Self::QuantityKindDefaultUnit
            | Self::QuantityKindUnits
            | Self::ReferenceMissing
            | Self::ReferenceOwnerMismatch
            | Self::ResourceKind
            | Self::ResourceLabel
            | Self::ResourceRoleCapacity
            | Self::ResourceRoleCount
            | Self::ResourceRoleLabel
            | Self::ResourceSignal
            | Self::RuleBounds
            | Self::RuleBudget
            | Self::RuleDefaultConflict
            | Self::RuleReference
            | Self::RuleRuntime
            | Self::RuleScript
            | Self::SymbolFieldMissing
            | Self::SymbolGridSheet
            | Self::SymbolPinDuplicate
            | Self::SymbolPinOffGrid
            | Self::SymbolUnitCount
            | Self::SymbolUnitEmpty
            | Self::SymbolUnitLabel
            | Self::TextContentKind
            | Self::TextEmpty
            | Self::TextTooLong
            | Self::TieAssembly
            | Self::TieBody
            | Self::TieBridge
            | Self::TieBridgeContact
            | Self::TieBridgeLands
            | Self::TieCurrentExceeded
            | Self::TieCurrentUnchecked
            | Self::TieEnds
            | Self::TieKelvinOffAnchor
            | Self::TieLoop
            | Self::TieOtherBridge
            | Self::TiePackage
            | Self::TieSameNet
            | Self::TieSecondJoin
            | Self::TieStarPoints
            | Self::TieUnownedBridge
            | Self::VariantSubstituteUnfit
            | Self::VariantSubstituteUnmet
            | Self::VariantSubstituteUnreviewed => DrcGateClass::Other,
        }
    }

    /// True for core copper, clearance, keepout, via, and hole DRC findings
    /// gated by autoroute, repair, fanout, polish, tune, and copper-impact.
    pub const fn is_routing_gate(self) -> bool {
        matches!(self.drc_gate_class(), DrcGateClass::RoutingGate)
    }

    /// True for findings gated by polish/gloss (all routing gates plus SI and
    /// dangling/acute copper quality checks).
    pub const fn is_polish_gate(self) -> bool {
        matches!(
            self.drc_gate_class(),
            DrcGateClass::RoutingGate | DrcGateClass::PolishQuality
        )
    }

    /// True for findings gated by differential-pair and length tuning.
    pub const fn is_tune_gate(self) -> bool {
        self.is_routing_gate() || matches!(self, Self::PairGap)
    }

    /// True for copper DRC findings tracked by interface copper-impact diffs.
    pub const fn is_copper_impact_drc(self) -> bool {
        self.is_routing_gate() || matches!(self, Self::BoardUnrouted | Self::BoardViaDangling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_drc_gate_code_exists_in_registry_and_excludes_bogus_names() {
        let routing: Vec<FindingCode> = FindingCode::ALL
            .iter()
            .copied()
            .filter(|c| c.is_routing_gate())
            .collect();
        let polish: Vec<FindingCode> = FindingCode::ALL
            .iter()
            .copied()
            .filter(|c| c.is_polish_gate())
            .collect();
        let tune: Vec<FindingCode> = FindingCode::ALL
            .iter()
            .copied()
            .filter(|c| c.is_tune_gate())
            .collect();
        let impact: Vec<FindingCode> = FindingCode::ALL
            .iter()
            .copied()
            .filter(|c| c.is_copper_impact_drc())
            .collect();

        assert!(!routing.is_empty());
        for code in routing
            .iter()
            .chain(&polish)
            .chain(&tune)
            .chain(&impact)
        {
            assert!(
                KNOWN_CODES.contains(&code.as_str()),
                "gate code {} missing from KNOWN_CODES",
                code.as_str()
            );
            assert_eq!(FindingCode::from_str(code.as_str()).ok(), Some(*code));
        }

        // Previously missing hole/via/class codes are now consistently gated.
        for required in [
            FindingCode::BoardHoleClearance,
            FindingCode::BoardHoleSpacing,
            FindingCode::BoardPadHoleClearance,
            FindingCode::BoardPadHoleSpacing,
            FindingCode::BoardViaDrillSize,
            FindingCode::BoardViaAnnularRing,
            FindingCode::BoardViaDrillClearance,
            FindingCode::BoardViaHoleSpacing,
            FindingCode::BoardViaAspectRatio,
            FindingCode::BoardViaInPadOpen,
            FindingCode::BoardViaSpan,
            FindingCode::BoardMicroviaStack,
            FindingCode::BoardViaClass,
            FindingCode::BoardClassLayer,
        ] {
            assert!(required.is_routing_gate(), "{required} must be routing gate");
            assert!(required.is_polish_gate(), "{required} must be polish gate");
            assert!(required.is_tune_gate(), "{required} must be tune gate");
            assert!(
                required.is_copper_impact_drc(),
                "{required} must be copper-impact DRC"
            );
        }

        // Non-existent legacy string names from the old fanout list cannot resolve.
        assert!(FindingCode::from_str("board.via_drill").is_err());
        assert!(FindingCode::from_str("board.via_annular").is_err());
    }
}
