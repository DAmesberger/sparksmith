//! `L0` Motif-Based 2L/4L/6L/8L Synthetic Board Generator, Deterministic
//! Craftsmanship Metrics Evaluator, and `L1` Self-Play Oracle Trace Exporter.
//!
//! Offline-first & deterministic:
//! - Uses a fixed `SplitMix64` PRNG and `BTreeMap`/`BTreeSet` everywhere.
//! - Builds every synthetic `RuleProfile` and component library programmatically
//!   (zero `include_str!` / `include_bytes!`, obeying `no-builtin-data`).
//! - Produces valid `Project` documents that pass `validate::project` across
//!   2L, 4L, 6L, and 8L stackups and `Easy`/`Medium`/`Dense`/`Congested` grades.
use super::board::{AutoroutePlan, AutorouteReport, plan_autoroute};
use super::floorplan::{FloorplanGuidance, nets_leaving_floorplan_corridors};
use super::global::{
    AutorouteBrief, GlobalPlan, RoundTelemetry, solve_global_with_context_and_strategy,
};
use super::profile::RoutingProfile;
use super::strategy::{
    L3A_NUM_FEATURES, L3B_NUM_FEATURES, L4_NUM_FEATURES, L6_NUM_FEATURES, build_l3b_portal_graph,
    build_l4_floorplan_graph, extract_l3a_features,
};
use super::topo::SpaceGraphAux;
use crate::diagnostics::{Error, Result};
use crate::geometry::{Bounds, Point, segment_distance};
use crate::ids::{
    BindingRef, ComponentRef, DefinitionId, Endpoint, FootprintRef, FunctionId, GraphicId, Id,
    PackageRef, PackageTerminalId, PadId, Revision, SheetId, SymbolRef, TerminalId, UnitId,
};
use crate::layout::connectivity::CopperGraph;
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::limits::BoardRules;
use crate::layout::return_path::ReferencePlaneIndex;
use crate::layout::route_space::RouteSpace;
use crate::library::graphics::{self, HAlign, Justify, PIN_TEXT_HEIGHT, TextContent, VAlign};
use crate::library::{
    BindingDefinition, ComponentDefinition, DefinitionMeta, FootprintDefinition, ModelPlacement,
    Outline, PackageDefinition, PackageModel, PackageTerminal, Pad, Published, Rotation, Segment,
    SymbolDefinition, Terminal, TerminalClass, TerminalMap, Unit,
};
use crate::model::fill::{Fill, FillRegion, FillSettings, Keepout, KeepoutLayers, KeepoutRules};
use crate::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, Floorplan, LayerMap,
    OrientedEdge, PlanArea, PlanCorner, PlanCorridor, PlanEdge, PlanEdgeKind, PowerBranch,
    PowerCarrier, PowerLoad, PowerRailPlan,
};
use crate::model::{
    BarrelPlating, BoardShape, ComponentInstance, CopperFoil, CopperLayer, Dielectric,
    DielectricKind, GlassStyle, Label, LabelKind, LabelRef, Layer, Net, NewBoard, PhysicalChoice,
    Placement, PortShape, Project, Stackup, SymbolOccurrence, Track, Via, Wire, WireEnd,
};
use crate::rules::signal::{DiffPair, DiffPairId};
use crate::rules::{
    CopperObject, DrillFiles, PadConnection, ProfileSource, ProjectRules, RuleEntry, RuleKey,
    RuleProfile, RuleValue,
};
use crate::units::{Angle, Nm, PointNm};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG (zero external deps, cross-platform identical)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

// ---------------------------------------------------------------------------
// L0 Synthetic Board Configuration & Public API
// ---------------------------------------------------------------------------

/// PCB stackup family for `L0` motif generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackupKind {
    TwoLayer,
    FourLayer,
    SixLayer,
    EightLayer,
}

impl StackupKind {
    pub const ALL: [Self; 4] = [
        Self::TwoLayer,
        Self::FourLayer,
        Self::SixLayer,
        Self::EightLayer,
    ];

    pub fn layer_count(self) -> usize {
        match self {
            Self::TwoLayer => 2,
            Self::FourLayer => 4,
            Self::SixLayer => 6,
            Self::EightLayer => 8,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TwoLayer => "2L",
            Self::FourLayer => "4L",
            Self::SixLayer => "6L",
            Self::EightLayer => "8L",
        }
    }
}

/// Congestion & density difficulty grade for `L0` synthetic boards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifficultyGrade {
    Easy,
    Medium,
    Dense,
    Congested,
}

impl DifficultyGrade {
    pub const ALL: [Self; 4] = [Self::Easy, Self::Medium, Self::Dense, Self::Congested];

    pub fn label(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Medium => "medium",
            Self::Dense => "dense",
            Self::Congested => "congested",
        }
    }
}

/// Seeded parameters for generating one `L0` synthetic board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthBoardConfig {
    pub seed: u64,
    pub stackup: StackupKind,
    pub difficulty: DifficultyGrade,
}

impl SynthBoardConfig {
    pub fn board_id(self) -> String {
        format!(
            "synth_{}_{}_s{:06}",
            self.stackup.label(),
            self.difficulty.label(),
            self.seed
        )
    }
}

/// Build a complete, valid synthetic `RuleProfile` programmatically without
/// embedding external library files (`no-builtin-data` compliant).
pub fn synth_rule_profile(fine_pitch: bool) -> Result<RuleProfile> {
    let clearance: f64 = if fine_pitch { 0.125 } else { 0.15 };
    let track_default: f64 = if fine_pitch { 0.15 } else { 0.2 };
    let track_min: f64 = if fine_pitch { 0.1 } else { 0.125 };
    let via_drill: f64 = if fine_pitch { 0.2 } else { 0.3 };
    let via_diam: f64 = if fine_pitch { 0.45 } else { 0.6 };
    let edge_clear: f64 = 0.3;
    let hole_clear: f64 = 0.22;

    let mut entries = BTreeMap::new();
    let v = |rv: RuleValue| RuleEntry::value(rv, "synthetic routing benchmark");

    for key in RuleKey::all() {
        if key.optional() {
            continue;
        }
        let val = match key {
            RuleKey::TrackWidthMin => RuleValue::Length(nm_mm(track_min)),
            RuleKey::TrackWidthDefault => RuleValue::Length(nm_mm(track_default)),
            RuleKey::Clearance { a, b } => {
                let d = if a == CopperObject::BoardEdge || b == CopperObject::BoardEdge {
                    edge_clear
                } else if matches!(
                    a,
                    CopperObject::ViaHole | CopperObject::PthHole | CopperObject::NpthHole
                ) || matches!(
                    b,
                    CopperObject::ViaHole | CopperObject::PthHole | CopperObject::NpthHole
                ) {
                    hole_clear
                } else {
                    clearance
                };
                RuleValue::Length(nm_mm(d))
            }
            RuleKey::DrillMin => RuleValue::Length(nm_mm(0.15)),
            RuleKey::ViaAnnularRingMin => RuleValue::Length(nm_mm(0.1)),
            RuleKey::PthAnnularRingMin => RuleValue::Length(nm_mm(0.1)),
            RuleKey::NpthAnnularRingMin => RuleValue::Length(nm_mm(0.0)),
            RuleKey::AspectRatioMax => RuleValue::Ratio(None),
            RuleKey::ViaDrillDefault => RuleValue::Length(nm_mm(via_drill)),
            RuleKey::ViaDiameterDefault => RuleValue::Length(nm_mm(via_diam)),
            RuleKey::MaskExpansion => RuleValue::Length(nm_mm(0.05)),
            RuleKey::MaskWebMin => RuleValue::Length(nm_mm(0.1)),
            RuleKey::ViaTenting => RuleValue::ViaTenting(crate::model::ViaTenting::Both),
            RuleKey::SilkLineWidthMin => RuleValue::Length(nm_mm(0.1)),
            RuleKey::SilkTextHeightMin => RuleValue::Length(nm_mm(0.6)),
            RuleKey::SilkPadClearance => RuleValue::Length(nm_mm(0.0)),
            RuleKey::SilkEdgeClearance => RuleValue::Length(nm_mm(0.0)),
            RuleKey::PasteReduction => RuleValue::Length(nm_mm(0.0)),
            RuleKey::CourtyardClearance => RuleValue::Length(nm_mm(0.0)),
            RuleKey::FillClearance => RuleValue::Length(nm_mm(clearance.max(0.18))),
            RuleKey::FillWidthMin => RuleValue::Length(nm_mm(0.2)),
            RuleKey::ThermalSpokeWidth => RuleValue::Length(nm_mm(0.25)),
            RuleKey::ThermalSpokeCount => RuleValue::Count(4),
            RuleKey::ThermalGap => RuleValue::Length(nm_mm(0.2)),
            RuleKey::ThermalAngle => RuleValue::Angle(Angle::normalized(45_000)),
            RuleKey::FillConnection => RuleValue::Connection(PadConnection::Thermal),
            RuleKey::IslandAreaMin => RuleValue::Area(0),
            RuleKey::GullWingWidthExtra => RuleValue::Length(nm_mm(0.15)),
            RuleKey::ChipGapMin => RuleValue::Length(nm_mm(0.15)),
            RuleKey::ExposedPadClearance => RuleValue::Length(nm_mm(0.15)),
            RuleKey::GullWingToeShift => RuleValue::Length(nm_mm(0.1)),
            RuleKey::ThtDrillClearance => RuleValue::Length(nm_mm(0.25)),
            RuleKey::ThtLandExtra => RuleValue::Length(nm_mm(0.5)),
            RuleKey::ThtLandGap => RuleValue::Length(nm_mm(0.2)),
            RuleKey::CopperAngleMin => RuleValue::Angle(Angle::ZERO),
            RuleKey::SliverWidthMin => RuleValue::Length(nm_mm(0.0)),
            RuleKey::BoardOutlineFit => RuleValue::Length(nm_mm(0.01)),
            RuleKey::SilkTextStrokeShare => RuleValue::Fraction(0.14),
            RuleKey::PairGapTolerance => RuleValue::Length(nm_mm(0.02)),
            RuleKey::PairGapToleranceShare => RuleValue::Fraction(0.1),
            _ => continue,
        };
        entries.insert(key, v(val));
    }

    RuleProfile::new(
        if fine_pitch {
            "synth-fine"
        } else {
            "synth-standard"
        },
        if fine_pitch {
            "Synthetic Fine Pitch"
        } else {
            "Synthetic Standard"
        },
        ProfileSource {
            publisher: "Sparksmith synthetic generator".into(),
            document: "L0 motif benchmark profile".into(),
            url: String::new(),
            date: "2026-12-09".into(),
            notes: "Programmatic rule profile for offline synthetic autorouter training.".into(),
        },
        DrillFiles::Finished {
            source: "Synthetic generator".into(),
        },
        entries,
    )
}

/// Generate a deterministic, valid `L0` motif-based synthetic PCB `Project`.
pub fn generate_synth_board(config: SynthBoardConfig) -> Result<Project> {
    let mut rng = SplitMix64::new(
        config.seed
            ^ ((config.stackup.layer_count() as u64).wrapping_mul(0x517c_c1b7_2722_0a95))
            ^ ((config.difficulty as u64).wrapping_mul(0x94d0_49bb_1331_11eb)),
    );
    let fine_pitch = matches!(
        config.stackup,
        StackupKind::SixLayer | StackupKind::EightLayer
    ) || matches!(
        config.difficulty,
        DifficultyGrade::Dense | DifficultyGrade::Congested
    );
    let (board_w, board_h) = match (config.stackup, config.difficulty) {
        (StackupKind::TwoLayer, DifficultyGrade::Easy) => (56.0, 40.0),
        (StackupKind::TwoLayer, DifficultyGrade::Medium) => (52.0, 38.0),
        (StackupKind::TwoLayer, DifficultyGrade::Dense) => (48.0, 34.0),
        (StackupKind::TwoLayer, DifficultyGrade::Congested) => (44.0, 32.0),
        (StackupKind::FourLayer, DifficultyGrade::Easy) => (64.0, 44.0),
        (StackupKind::FourLayer, DifficultyGrade::Medium) => (58.0, 42.0),
        (StackupKind::FourLayer, DifficultyGrade::Dense) => (54.0, 38.0),
        (StackupKind::FourLayer, DifficultyGrade::Congested) => (48.0, 36.0),
        (StackupKind::SixLayer, DifficultyGrade::Easy) => (68.0, 48.0),
        (StackupKind::SixLayer, DifficultyGrade::Medium) => (62.0, 44.0),
        (StackupKind::SixLayer, DifficultyGrade::Dense) => (56.0, 40.0),
        (StackupKind::SixLayer, DifficultyGrade::Congested) => (52.0, 38.0),
        (StackupKind::EightLayer, DifficultyGrade::Easy) => (72.0, 50.0),
        (StackupKind::EightLayer, DifficultyGrade::Medium) => (66.0, 46.0),
        (StackupKind::EightLayer, DifficultyGrade::Dense) => (60.0, 42.0),
        (StackupKind::EightLayer, DifficultyGrade::Congested) => (54.0, 40.0),
    };

    let mut b = BoardBuilder::new(
        config.board_id(),
        [board_w, board_h],
        build_stackup(config.stackup),
        synth_rule_profile(fine_pitch)?,
    );

    // Register reusable footprint/component families.
    let chip_0603 = b.register_part(
        "C0603",
        "C",
        &[[-0.85, 0.0], [0.85, 0.0]],
        [0.8, 0.9],
        [2.2, 1.3, 0.8],
    )?;
    let res_0603 = b.register_part(
        "R0603",
        "R",
        &[[-0.85, 0.0], [0.85, 0.0]],
        [0.8, 0.9],
        [2.2, 1.3, 0.8],
    )?;
    let xtal_4 = b.register_part(
        "XTAL4",
        "Y",
        &[[-1.1, -0.8], [1.1, -0.8], [1.1, 0.8], [-1.1, 0.8]],
        [0.9, 0.7],
        [3.2, 2.5, 0.9],
    )?;
    let ldo_3 = b.register_part(
        "LDO3",
        "U",
        &[[-1.5, -1.1], [0.0, -1.1], [1.5, -1.1], [0.0, 1.2]],
        [0.9, 1.0],
        [4.5, 3.6, 1.5],
    )?;
    let conn_6 = b.register_part(
        "CONN6",
        "J",
        &[
            [0.0, -3.75],
            [0.0, -2.25],
            [0.0, -0.75],
            [0.0, 0.75],
            [0.0, 2.25],
            [0.0, 3.75],
        ],
        [1.4, 0.75],
        [3.0, 9.0, 3.2],
    )?;

    let mcu_pins = match (config.stackup, config.difficulty) {
        (StackupKind::TwoLayer, DifficultyGrade::Easy) => 16,
        (StackupKind::TwoLayer, _) => 20,
        (StackupKind::FourLayer, DifficultyGrade::Easy) => 20,
        (StackupKind::FourLayer, _) => 24,
        (StackupKind::SixLayer, DifficultyGrade::Easy) => 24,
        (StackupKind::SixLayer, _) => 32,
        (StackupKind::EightLayer, DifficultyGrade::Easy) => 25,
        (StackupKind::EightLayer, _) => 36,
    };

    let mcu_part = if config.stackup == StackupKind::EightLayer {
        // Dense BGA array escape motif on 8L.
        let side = if mcu_pins == 25 { 5 } else { 6 };
        let pitch: f64 = match config.difficulty {
            DifficultyGrade::Easy => 1.27,
            DifficultyGrade::Medium => 1.1,
            DifficultyGrade::Dense => 1.0,
            DifficultyGrade::Congested => 0.9,
        };
        let pad_d = (pitch * 0.42).clamp(0.32, 0.48);
        let pads = bga_grid_pads(side, pitch);
        let body = side as f64 * pitch + 1.0;
        b.register_part("BGA_MCU", "U", &pads, [pad_d, pad_d], [body, body, 1.2])?
    } else {
        // Perimeter QFN with realistic pitch (0.5 mm on 4L/6L, 0.45 mm dense 6L, 0.8 mm on 2L).
        let per_side = (mcu_pins / 4).max(4);
        let pitch: f64 = match (config.stackup, config.difficulty) {
            (StackupKind::TwoLayer, _) => 0.85,
            (StackupKind::FourLayer, DifficultyGrade::Easy | DifficultyGrade::Medium) => 0.65,
            (StackupKind::FourLayer, _) => 0.55,
            (StackupKind::SixLayer, DifficultyGrade::Easy) => 0.55,
            (StackupKind::SixLayer, _) => 0.48,
            (StackupKind::EightLayer, _) => 0.5,
        };
        let pad_w = (pitch * 0.48).clamp(0.20, 0.36);
        let pad_l = 0.70;
        let (pads, body) = qfn_perimeter_pads(per_side, pitch, pad_w, pad_l);
        b.register_part_sized("QFN_MCU", "U", &pads, [body, body, 0.9])?
    };

    let bus_hdr_pins: usize = match config.stackup {
        StackupKind::TwoLayer => 6,
        StackupKind::FourLayer => 8,
        StackupKind::SixLayer => 10,
        StackupKind::EightLayer => 10,
    };
    let hdr_pitch = if bus_hdr_pins >= 10 { 1.5 } else { 2.0 };
    let hdr_pads: Vec<Point> = (0..bus_hdr_pins)
        .map(|i| {
            let y = (i as f64 - 0.5 * (bus_hdr_pins as f64 - 1.0)) * hdr_pitch;
            [0.0, y]
        })
        .collect();
    let hdr_part = b.register_part(
        "HDR_BUS",
        "J",
        &hdr_pads,
        [1.3, (hdr_pitch * 0.45).min(0.85)],
        [2.5, bus_hdr_pins as f64 * hdr_pitch + 1.0, 5.0],
    )?;

    // Place central MCU with mild deterministic jitter.
    let mcu_x = (0.48 * board_w + rng.range_f64(-2.0, 2.0)).clamp(16.0, board_w - 16.0);
    let mcu_y = (0.50 * board_h + rng.range_f64(-1.5, 1.5)).clamp(13.0, board_h - 13.0);
    let mcu = b.place_instance(mcu_part, "U1", [mcu_x, mcu_y], 0.0, Layer::Top)?;
    let total_mcu_pins = b.terminal_count(mcu_part);

    // Place LDO/Buck power stage near top-left.
    let ldo_x = 9.0 + rng.range_f64(-1.0, 1.5);
    let ldo_y = board_h - 8.5 + rng.range_f64(-1.0, 1.0);
    let ldo = b.place_instance(ldo_3, "U2", [ldo_x, ldo_y], 0.0, Layer::Top)?;

    // Place Crystal near bottom-left of MCU.
    let xtal_x = (mcu_x - 10.5).clamp(8.0, board_w - 10.0);
    let xtal_y = (mcu_y - 8.0).clamp(6.5, board_h - 8.0);
    let xtal = b.place_instance(xtal_4, "Y1", [xtal_x, xtal_y], 0.0, Layer::Top)?;

    // Place decoupling capacitor ring around MCU (4 caps).
    let decap_offsets = [[-8.0, 6.5], [8.0, 6.5], [-8.0, -5.5], [8.0, -6.5]];
    let mut decaps = Vec::new();
    for (idx, &[dx, dy]) in decap_offsets.iter().enumerate() {
        let cx = (mcu_x + dx).clamp(5.0, board_w - 5.0);
        let cy = (mcu_y + dy).clamp(5.0, board_h - 5.0);
        let rot = if idx % 2 == 0 { 0.0 } else { 90.0 };
        let c = b.place_instance(
            chip_0603,
            &format!("C{}", idx + 1),
            [cx, cy],
            rot,
            Layer::Top,
        )?;
        decaps.push(c);
    }

    // Place edge connector on left side (USB / high-speed diff pairs on 4L/6L/8L; sensor on 2L).
    let conn_y = (0.45 * board_h + rng.range_f64(-2.0, 2.0)).clamp(10.0, board_h - 10.0);
    let edge_conn = b.place_instance(conn_6, "J1", [5.0, conn_y], 0.0, Layer::Top)?;

    // Place parallel / SPI / I2C bus header on right side.
    let hdr_y = (0.50 * board_h + rng.range_f64(-1.5, 1.5)).clamp(12.0, board_h - 12.0);
    let bus_hdr = b.place_instance(hdr_part, "J2", [board_w - 5.0, hdr_y], 0.0, Layer::Top)?;

    // Extra pull-up / series termination resistors for denser motifs.
    let extra_r_count = match config.difficulty {
        DifficultyGrade::Easy => 2,
        DifficultyGrade::Medium => 3,
        DifficultyGrade::Dense => 4,
        DifficultyGrade::Congested => 5,
    };
    let mut resistors = Vec::new();
    for i in 0..extra_r_count {
        let rx = (mcu_x + 11.5).clamp(10.0, board_w - 10.5);
        let ry = (mcu_y - 6.0 + (i as f64) * 3.2).clamp(5.0, board_h - 5.0);
        let r = b.place_instance(res_0603, &format!("R{}", i + 1), [rx, ry], 0.0, Layer::Top)?;
        resistors.push(r);
    }

    // Optional second edge connector for 6L/8L multi-diff-pair motifs.
    let extra_conn = if matches!(
        config.stackup,
        StackupKind::SixLayer | StackupKind::EightLayer
    ) {
        let cy2 = (board_h - 9.5).clamp(10.0, board_h - 7.5);
        Some(b.place_instance(conn_6, "J3", [board_w - 15.0, cy2], 90.0, Layer::Top)?)
    } else {
        None
    };

    // --- Wire up realistic electrical nets ---
    let mut next_pin = 1usize;
    let take_mcu_pin = |cursor: &mut usize| -> TerminalId {
        let p = ((*cursor - 1) % total_mcu_pins) + 1;
        *cursor += 1;
        TerminalId(p as u32)
    };

    // Power & ground nets.
    b.connect_net("VIN", ldo, TerminalId(1));
    b.connect_net("VIN", edge_conn, TerminalId(1));

    b.connect_net("GND", ldo, TerminalId(2));
    b.connect_net("GND", ldo, TerminalId(4));
    b.connect_net("GND", edge_conn, TerminalId(6));
    b.connect_net("GND", bus_hdr, TerminalId(bus_hdr_pins as u32));
    b.connect_net("GND", xtal, TerminalId(2));
    b.connect_net("GND", xtal, TerminalId(4));
    b.connect_net("GND", mcu, take_mcu_pin(&mut next_pin));
    b.connect_net("GND", mcu, take_mcu_pin(&mut next_pin));
    for &c in &decaps {
        b.connect_net("GND", c, TerminalId(2));
    }

    b.connect_net("+3V3", ldo, TerminalId(3));
    b.connect_net("+3V3", bus_hdr, TerminalId(1));
    b.connect_net("+3V3", mcu, take_mcu_pin(&mut next_pin));
    b.connect_net("+3V3", mcu, take_mcu_pin(&mut next_pin));
    for &c in &decaps {
        b.connect_net("+3V3", c, TerminalId(1));
    }

    // Crystal differential / clock net pair.
    b.connect_net("XTAL_IN", mcu, take_mcu_pin(&mut next_pin));
    b.connect_net("XTAL_IN", xtal, TerminalId(1));
    b.connect_net("XTAL_OUT", mcu, take_mcu_pin(&mut next_pin));
    b.connect_net("XTAL_OUT", xtal, TerminalId(3));

    // Edge differential pair #1 (USB_DP / USB_DM on 4L/6L/8L; I2C on 2L).
    let mut diff_pair_names: Vec<(&str, &str, &str)> = Vec::new();
    if config.stackup == StackupKind::TwoLayer {
        b.connect_net("I2C_SDA", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("I2C_SDA", edge_conn, TerminalId(2));
        b.connect_net("I2C_SCL", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("I2C_SCL", edge_conn, TerminalId(3));
        b.connect_net("SENS_INT", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("SENS_INT", edge_conn, TerminalId(4));
        b.connect_net("SENS_RST", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("SENS_RST", edge_conn, TerminalId(5));
    } else {
        b.connect_net("USB_DP", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("USB_DP", edge_conn, TerminalId(2));
        b.connect_net("USB_DM", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("USB_DM", edge_conn, TerminalId(3));
        diff_pair_names.push(("USB_D", "USB_DP", "USB_DM"));

        b.connect_net("USB_CC1", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("USB_CC1", edge_conn, TerminalId(4));
        b.connect_net("USB_CC2", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("USB_CC2", edge_conn, TerminalId(5));
    }

    // Multi-diff-pair high-speed links on 6L and 8L.
    if let Some(j3) = extra_conn {
        b.connect_net("GND", j3, TerminalId(1));
        b.connect_net("HS0_P", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("HS0_P", j3, TerminalId(2));
        b.connect_net("HS0_N", mcu, take_mcu_pin(&mut next_pin));
        b.connect_net("HS0_N", j3, TerminalId(3));
        diff_pair_names.push(("HS0", "HS0_P", "HS0_N"));

        if config.stackup == StackupKind::EightLayer {
            b.connect_net("HS1_P", mcu, take_mcu_pin(&mut next_pin));
            b.connect_net("HS1_P", j3, TerminalId(4));
            b.connect_net("HS1_N", mcu, take_mcu_pin(&mut next_pin));
            b.connect_net("HS1_N", j3, TerminalId(5));
            diff_pair_names.push(("HS1", "HS1_P", "HS1_N"));
        } else {
            b.connect_net("ANALOG_IN", mcu, take_mcu_pin(&mut next_pin));
            b.connect_net("ANALOG_IN", j3, TerminalId(4));
            b.connect_net("ANALOG_REF", mcu, take_mcu_pin(&mut next_pin));
            b.connect_net("ANALOG_REF", j3, TerminalId(5));
        }
        b.connect_net("+3V3", j3, TerminalId(6));
    }

    // Parallel / SPI data bus from MCU to right header through optional series resistors.
    let mut bus_net_names = Vec::new();
    let bus_signal_pins = bus_hdr_pins.saturating_sub(2);
    for i in 0..bus_signal_pins {
        let hdr_pin = TerminalId((i + 2) as u32);
        let sig_name = format!("BUS_D{i}");
        if let Some(&res) = resistors.get(i) {
            let pre_name = format!("BUS_PRE{i}");
            b.connect_net(&pre_name, mcu, take_mcu_pin(&mut next_pin));
            b.connect_net(&pre_name, res, TerminalId(1));
            b.connect_net(&sig_name, res, TerminalId(2));
            b.connect_net(&sig_name, bus_hdr, hdr_pin);
            bus_net_names.push(pre_name);
            bus_net_names.push(sig_name);
        } else {
            b.connect_net(&sig_name, mcu, take_mcu_pin(&mut next_pin));
            b.connect_net(&sig_name, bus_hdr, hdr_pin);
            bus_net_names.push(sig_name);
        }
    }
    // Wire any remaining pull-up resistors to +3V3 and spare MCU pins.
    for (idx, &res) in resistors.iter().enumerate().skip(bus_signal_pins) {
        let gpio = format!("GPIO_{idx}");
        b.connect_net("+3V3", res, TerminalId(1));
        b.connect_net(&gpio, res, TerminalId(2));
        b.connect_net(&gpio, mcu, take_mcu_pin(&mut next_pin));
    }

    // Finalize schematic wires/labels/nets so `nets::validate` passes cleanly.
    let (mut project, net_ids) = b.finish()?;

    // Register differential pairs in `project.rules.diff_pairs`.
    let mut dp_ids: Vec<DiffPairId> = Vec::new();
    for (dp_name, pos_name, neg_name) in &diff_pair_names {
        if let (Some(&pos), Some(&neg)) = (net_ids.get(*pos_name), net_ids.get(*neg_name)) {
            let dp_id = DiffPairId(project.rules.next_pair);
            project.rules.next_pair += 1;
            project.rules.diff_pairs.push(DiffPair {
                id: dp_id,
                name: (*dp_name).into(),
                positive: pos,
                negative: neg,
                target: None,
                endpoints: None,
            });
            dp_ids.push(dp_id);
        }
    }

    // Add board-wide reference plane pours for 4L / 6L / 8L (and Bottom GND on 2L Dense/Congested).
    let gnd_id = net_ids.get("GND").copied();
    let pwr_id = net_ids.get("+3V3").copied();
    let board_outline = rect_outline(0.0, 0.0, board_w, board_h);
    let mut add_plane_fill = |name: &str, net: Option<Id>, layer: CopperLayer| {
        let fid = project.next_id;
        project.next_id += 1;
        project.fills.push(Fill {
            id: fid,
            name: name.into(),
            net,
            layer,
            region: FillRegion::Board,
            outline: board_outline.clone(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
    };
    match config.stackup {
        StackupKind::TwoLayer => {
            if matches!(
                config.difficulty,
                DifficultyGrade::Medium | DifficultyGrade::Dense | DifficultyGrade::Congested
            ) {
                add_plane_fill("GND_BOT", gnd_id, CopperLayer::Bottom);
            }
        }
        StackupKind::FourLayer => {
            add_plane_fill("GND_L2", gnd_id, CopperLayer::Inner(1));
            add_plane_fill("PWR_L3", pwr_id, CopperLayer::Inner(2));
        }
        StackupKind::SixLayer => {
            add_plane_fill("GND_L2", gnd_id, CopperLayer::Inner(1));
            add_plane_fill("PWR_L5", pwr_id, CopperLayer::Inner(4));
        }
        StackupKind::EightLayer => {
            add_plane_fill("GND_L2", gnd_id, CopperLayer::Inner(1));
            add_plane_fill("PWR_L4", pwr_id, CopperLayer::Inner(3));
            add_plane_fill("GND_L5", gnd_id, CopperLayer::Inner(4));
            add_plane_fill("GND_L7", gnd_id, CopperLayer::Inner(6));
        }
    }

    // Add corner mounting keepouts (and corridor pinch keepouts on Dense/Congested 4L/6L/8L).
    let mut add_keepout = |name: &str, x0: f64, y0: f64, x1: f64, y1: f64| {
        let kid = project.next_id;
        project.next_id += 1;
        project.keepouts.push(Keepout {
            id: kid,
            name: name.into(),
            layers: KeepoutLayers::All,
            outline: rect_outline(x0, y0, x1, y1),
            forbid: KeepoutRules {
                tracks: true,
                vias: true,
                fills: false,
                pads: false,
            },
        });
    };
    if config.stackup != StackupKind::TwoLayer {
        add_keepout("MTG_BL", 1.2, 1.2, 3.6, 3.6);
        add_keepout("MTG_BR", board_w - 3.6, 1.2, board_w - 1.2, 3.6);
        add_keepout(
            "MTG_TR",
            board_w - 3.6,
            board_h - 3.6,
            board_w - 1.2,
            board_h - 1.2,
        );
    }
    if matches!(
        config.difficulty,
        DifficultyGrade::Dense | DifficultyGrade::Congested
    ) && matches!(
        config.stackup,
        StackupKind::FourLayer | StackupKind::SixLayer | StackupKind::EightLayer
    ) {
        // Tight corridor pinch keepout above the bus spine.
        let px = mcu_x + 6.5;
        let py0 = (mcu_y + 9.0).min(board_h - 5.5);
        let py1 = (py0 + 3.0).min(board_h - 2.0);
        if py1 - py0 >= 1.5 {
            add_keepout("PINCH_TOP", px, py0, px + 2.5, py1);
        }
    }

    // Build a valid, non-overlapping Floorplan with areas, corridors, fast_lanes, and PowerRailPlan.
    let fp = build_synth_floorplan(
        &mut project.next_id,
        config,
        [board_w, board_h],
        [mcu_x, mcu_y],
        [5.0, conn_y],
        [board_w - 5.0, hdr_y],
        ldo,
        mcu,
        &dp_ids,
        &bus_net_names,
        &net_ids,
    );
    project.floorplan = fp.into();

    // Compute initial pours so plane-connected pads are known before routing.
    if !project.fills.is_empty() {
        let mut cache = FillCache::default();
        if let Ok(computed) = compute_stale(&project, &mut cache)
            && !computed.is_empty()
        {
            let map: BTreeMap<Id, crate::model::fill::FilledCopper> =
                computed.into_iter().collect();
            for fill in project.fills.iter_mut() {
                if let Some(c) = map.get(&fill.id) {
                    fill.computed = Some(c.clone());
                }
            }
        }
    }

    Ok(project)
}

// ---------------------------------------------------------------------------
// Deterministic Craftsmanship Metrics (Founder A5 / L1 / L6 objective)
// ---------------------------------------------------------------------------

/// Deterministic routing quality metrics capturing visual cleanliness and
/// senior-engineer craftsmanship beyond raw 0-DRC completion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CraftsmanshipMetrics {
    /// Total non-collinear track corners across all routed nets and layers.
    pub bend_count: usize,
    /// Count of short non-exit track segments (`len < 2 * width`).
    pub micro_jog_count: usize,
    /// Fraction `[0.0, 1.0]` of corridor-assigned nets staying cleanly inside
    /// their floorplan corridor on a consistent layer.
    pub corridor_adherence: f64,
    /// Total via count on the routed board.
    pub via_count: usize,
    /// Normalized average clearance margin `[0.0, 1.0]` rewarding traces
    /// centered away from minimum-clearance wall-hugging.
    pub clearance_margin_score: f64,
    /// Composite deterministic score in `[0.0, 1.0]` (higher is cleaner).
    pub craftsmanship_score: f64,
}

/// Apply an `AutoroutePlan` onto a cloned `Project` so craftsmanship and
/// geometry metrics can be measured directly on the realized copper.
pub fn apply_plan_to_clone(project: &Project, plan: &AutoroutePlan) -> Project {
    let mut routed = project.clone();
    for request in &plan.pin_swaps {
        let _ = crate::layout::pin_swap::apply_pin_swap(&mut routed, request);
    }
    if !plan.removed_vias.vias.is_empty() || !plan.edits.remove_vias.is_empty() {
        let mut rm: BTreeSet<Id> = plan.removed_vias.vias.iter().copied().collect();
        rm.extend(plan.edits.remove_vias.iter().copied());
        routed.vias.retain(|v| !rm.contains(&v.id));
    }
    if !plan.removed_vias.tracks.is_empty() || !plan.edits.remove.is_empty() {
        let mut rm: BTreeSet<Id> = plan.removed_vias.tracks.iter().copied().collect();
        rm.extend(plan.edits.remove.iter().copied());
        routed.tracks.retain(|t| !rm.contains(&t.id));
    }
    for rep in &plan.edits.replace {
        if let Some(t) = routed.tracks.iter_mut().find(|t| t.id == rep.id) {
            *t = rep.clone();
        }
    }
    for rest in &plan.edits.restore {
        routed.tracks.push(rest.clone());
    }
    for mv in &plan.edits.move_vias {
        if let Some(v) = routed.vias.iter_mut().find(|v| v.id == mv.id) {
            v.position = point_nm(mv.position);
        }
    }
    for add_t in &plan.edits.add {
        let id = routed.next_id;
        routed.next_id += 1;
        routed.tracks.push(Track {
            id,
            net: add_t.net,
            start: point_nm(add_t.start),
            end: point_nm(add_t.end),
            width_nm: nm_mm(add_t.width),
            layer: add_t.layer,
            arc: None,
            teardrop: None,
            locked: false,
        });
    }
    for add_v in &plan.edits.vias {
        let id = routed.next_id;
        routed.next_id += 1;
        routed.vias.push(Via {
            id,
            net: add_v.net,
            position: point_nm(add_v.position),
            drill_nm: nm_mm(add_v.drill),
            diameter_nm: nm_mm(add_v.diameter),
            span: add_v.span,
            tenting: add_v.tenting,
            fill: add_v.fill,
            backdrill: add_v.backdrill,
            locked: false,
        });
    }
    routed
}

/// Compute deterministic [`CraftsmanshipMetrics`] for a routed `Project`.
pub fn evaluate_craftsmanship(project: &Project, report: &AutorouteReport) -> CraftsmanshipMetrics {
    let snap = |p: Point| -> (i64, i64) {
        (
            (p[0] * 1000.0).round() as i64,
            (p[1] * 1000.0).round() as i64,
        )
    };

    // 1. Collect pad and via anchor points per net so pad/via exits are not
    //    penalized as micro-jogs.
    let copper_graph = CopperGraph::of(project);
    let pads = copper_graph.pads();
    let mut anchors_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for pad in pads {
        anchors_by_net
            .entry(pad.net)
            .or_default()
            .push(pad.position);
    }
    for via in &project.vias {
        anchors_by_net
            .entry(via.net)
            .or_default()
            .push(via.position_mm());
    }
    let near_anchor = |net: Id, pt: Point, tol: f64| -> bool {
        anchors_by_net.get(&net).is_some_and(|pts| {
            let tol2 = tol * tol;
            pts.iter().any(|&a| euclid_sq(a, pt) <= tol2)
        })
    };

    // 2. Count bends and micro-jogs per (net, layer).
    type VertexKey = (Id, CopperLayer, (i64, i64));
    let mut vertex_dirs: BTreeMap<VertexKey, Vec<[f64; 2]>> = BTreeMap::new();
    let mut micro_jog_count = 0usize;
    for t in &project.tracks {
        let t_start = t.start_mm();
        let t_end = t.end_mm();
        let t_width = t.width_mm();
        let dx = t_end[0] - t_start[0];
        let dy = t_end[1] - t_start[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-9 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        vertex_dirs
            .entry((t.net, t.layer, snap(t_start)))
            .or_default()
            .push([ux, uy]);
        vertex_dirs
            .entry((t.net, t.layer, snap(t_end)))
            .or_default()
            .push([-ux, -uy]);

        let exit_tol = (t_width * 1.5).max(0.35);
        if len < 2.0 * t_width
            && !near_anchor(t.net, t_start, exit_tol)
            && !near_anchor(t.net, t_end, exit_tol)
        {
            micro_jog_count += 1;
        }
    }

    let mut bend_count = 0usize;
    for dirs in vertex_dirs.values() {
        if dirs.len() == 2 {
            // Two collinear segments have opposite outgoing unit vectors (dot ≈ -1.0).
            let dot = dirs[0][0] * dirs[1][0] + dirs[0][1] * dirs[1][1];
            if dot > -0.9998 {
                bend_count += 1;
            }
        } else if dirs.len() > 2 {
            bend_count += dirs.len() - 2;
        }
    }

    // 3. Corridor adherence: fraction of corridor-assigned nets that stayed
    //    inside their corridor on a consistent layer.
    let mut corridor_nets: BTreeSet<Id> = BTreeSet::new();
    for lm in &project.floorplan.layers {
        for corr in &lm.corridors {
            for g in &corr.net_groups {
                match g {
                    CorridorNetGroup::Net { net } => {
                        corridor_nets.insert(*net);
                    }
                    CorridorNetGroup::DiffPair { pair } => {
                        if let Some(dp) = project.rules.diff_pair(*pair) {
                            corridor_nets.insert(dp.positive);
                            corridor_nets.insert(dp.negative);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let left_corridors = nets_leaving_floorplan_corridors(project);
    let corridor_adherence = if corridor_nets.is_empty() {
        1.0
    } else {
        let mut layers_by_net: BTreeMap<Id, BTreeSet<CopperLayer>> = BTreeMap::new();
        for t in &project.tracks {
            layers_by_net.entry(t.net).or_default().insert(t.layer);
        }
        let mut adherent = 0usize;
        for &net in &corridor_nets {
            let single_layer = layers_by_net.get(&net).is_some_and(|s| s.len() <= 1);
            if !left_corridors.contains(&net) && single_layer {
                adherent += 1;
            }
        }
        adherent as f64 / corridor_nets.len() as f64
    };

    // 4. Clearance margin score: average normalized extra clearance away from
    //    nearest foreign track or pad on the same layer.
    let rules = BoardRules::of(project);
    let mut margin_sum = 0.0;
    let mut margin_count = 0usize;
    let max_samples = project.tracks.len().min(512);
    let step = (project.tracks.len() / max_samples.max(1)).max(1);
    for (idx, t) in project.tracks.iter().enumerate().step_by(step) {
        let t_start = t.start_mm();
        let t_end = t.end_mm();
        let half_w = 0.5 * t.width_mm();
        let mut best_ratio = 1.0_f64;
        for (j, other) in project.tracks.iter().enumerate() {
            if idx == j || other.net == t.net || other.layer != t.layer {
                continue;
            }
            let dist = seg_to_seg_distance(t_start, t_end, other.start_mm(), other.end_mm())
                - half_w
                - 0.5 * other.width_mm();
            let req = rules
                .clearance(
                    CopperObject::Track,
                    Some(t.net),
                    CopperObject::Track,
                    Some(other.net),
                )
                .max(0.05);
            let ratio = ((dist - req) / (2.0 * req)).clamp(0.0, 1.0);
            best_ratio = best_ratio.min(ratio);
        }
        for pad in pads {
            if pad.net == t.net || !pad.on(t.layer) {
                continue;
            }
            let pad_r = 0.5 * (pad.size[0].max(pad.size[1]));
            let dist = segment_distance(pad.position, t_start, t_end) - half_w - pad_r;
            let req = rules
                .clearance(
                    CopperObject::Track,
                    Some(t.net),
                    CopperObject::Pad,
                    Some(pad.net),
                )
                .max(0.05);
            let ratio = ((dist - req) / (2.0 * req)).clamp(0.0, 1.0);
            best_ratio = best_ratio.min(ratio);
        }
        margin_sum += best_ratio;
        margin_count += 1;
    }
    let clearance_margin_score = if margin_count > 0 {
        (margin_sum / margin_count as f64).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let via_count = project.vias.len();
    let nets_denom = report.nets_routed.max(1) as f64;
    let bend_term = (-0.08 * (bend_count as f64 / nets_denom)).exp();
    let jog_term = (-0.25 * (micro_jog_count as f64 / nets_denom)).exp();
    let via_term = (-0.20 * (via_count as f64 / nets_denom)).exp();
    let craftsmanship_score = (0.25 * bend_term
        + 0.20 * jog_term
        + 0.25 * corridor_adherence.clamp(0.0, 1.0)
        + 0.15 * via_term
        + 0.15 * clearance_margin_score)
        .clamp(0.0, 1.0);

    CraftsmanshipMetrics {
        bend_count,
        micro_jog_count,
        corridor_adherence: round4(corridor_adherence),
        via_count,
        clearance_margin_score: round4(clearance_margin_score),
        craftsmanship_score: round4(craftsmanship_score),
    }
}

// ---------------------------------------------------------------------------
// L1 Self-Play Oracle Trace Exporter (JSONL records for tools/train-router)
// ---------------------------------------------------------------------------

/// Per-net L3a training example extracted from oracle self-play.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L3aTraceRecord {
    pub net_id: Id,
    pub features: [f64; L3A_NUM_FEATURES],
    /// Target priority score (higher = should route earlier).
    pub order_target: f64,
    /// Target rip-up victim suitability (higher = better rip-up candidate).
    pub victim_target: f64,
}

/// Per-board L3b portal graph + oracle congestion & craftsmanship-weighted
/// layer preference targets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L3bTraceRecord {
    pub node_features: Vec<[f64; L3B_NUM_FEATURES]>,
    pub edges: Vec<[usize; 2]>,
    /// Ground-truth congestion label per portal in `[0.0, 1.0]`.
    pub congestion_labels: Vec<f64>,
    /// Ground-truth craftsmanship-weighted layer/portal preference in `[-1.0, 1.0]`.
    pub layer_pref_targets: Vec<f64>,
}

/// Per-board L4 Floorplan graph + realized clean-pass / overflow target.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L4TraceRecord {
    pub node_features: Vec<[f64; L4_NUM_FEATURES]>,
    pub edges: Vec<[usize; 2]>,
    /// `0.0` when clean pass with zero overflows, `1.0` otherwise.
    pub overflow_label: f64,
    pub craftsmanship_score: f64,
}

/// Per-round L6 offline-RL PathFinder telemetry record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L6TraceRecord {
    pub round: usize,
    pub state: [f64; L6_NUM_FEATURES],
    pub action: [f64; 4],
    /// Step reward combining overflow reduction, via efficiency, and craftsmanship.
    pub reward: f64,
}

/// Complete JSONL-serializable oracle trace bundle for one board.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceBundle {
    pub board_id: String,
    pub stackup_layers: usize,
    pub difficulty: String,
    pub clean_pass: bool,
    pub drc_new: usize,
    pub open_connections: usize,
    pub total_vias: usize,
    pub total_length_mm: f64,
    pub craftsmanship: CraftsmanshipMetrics,
    pub l3a_records: Vec<L3aTraceRecord>,
    pub l3b_record: L3bTraceRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l4_record: Option<L4TraceRecord>,
    pub l6_records: Vec<L6TraceRecord>,
}

/// Run classical self-play on `project` and extract oracle-labeled `L3a`/`L3b`/
/// `L4`/`L6` trace records plus deterministic [`CraftsmanshipMetrics`].
pub fn extract_trace_record(
    board_id: String,
    difficulty: String,
    project: &Project,
    profile: &RoutingProfile,
) -> Result<TraceBundle> {
    let brief = AutorouteBrief {
        rip_up_existing: true,
        ..Default::default()
    };

    // Work on a stripped copy so RouteSpace & global solve match fresh routing.
    let mut bare = project.clone();
    bare.tracks.retain(|t| t.locked);
    bare.vias.retain(|v| v.locked);

    let space = RouteSpace::of(&bare);
    let ref_index = ReferencePlaneIndex::of(&bare);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let guidance = if !bare.floorplan.is_empty() {
        FloorplanGuidance::from_project(&bare, &space, profile)
    } else {
        FloorplanGuidance::default()
    };

    // 1. Run global PathFinder with round telemetry logging.
    let mut round_log: Vec<RoundTelemetry> = Vec::new();
    let global: GlobalPlan = solve_global_with_context_and_strategy(
        &bare,
        &brief,
        profile,
        &space,
        &aux,
        &guidance,
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        Some(&mut round_log),
    );

    // 2. Run full classical board realization and compute CraftsmanshipMetrics.
    let plan = plan_autoroute(&bare, &brief, profile)?;
    let routed_proj = apply_plan_to_clone(&bare, &plan);
    let craftsmanship = evaluate_craftsmanship(&routed_proj, &plan.report);

    // Build per-net summary lookups from the realized report.
    let row_by_net: BTreeMap<Id, &super::report::NetRouteRow> =
        plan.report.nets.iter().map(|r| (r.net, r)).collect();
    let mut overflow_nets: BTreeSet<Id> = BTreeSet::new();
    for ov in &global.portal_overflows {
        overflow_nets.extend(ov.nets.iter().copied());
    }
    for ov in &global.via_overflows {
        overflow_nets.extend(ov.nets.iter().copied());
    }

    // 3. Extract L3a records.
    let l3a_feats = extract_l3a_features(&global.tasks, &space, bare.board_size_mm());
    let mut l3a_records = Vec::with_capacity(global.tasks.len());
    for (task, feat) in global.tasks.iter().zip(l3a_feats) {
        let row = row_by_net.get(&task.net);
        let open_pen = row.map_or(0.0, |r| if r.open_connections > 0 { 1.5 } else { 0.0 });
        let detour_pen = row.map_or(0.0, |r| (r.detour_factor - 1.0).clamp(0.0, 2.0));
        let via_pen = row.map_or(0.0, |r| (r.vias as f64 * 0.25).min(1.5));
        let left_corr_pen = row.map_or(0.0, |r| if r.left_corridor { 0.8 } else { 0.0 });
        let ov_pen = if overflow_nets.contains(&task.net) {
            1.2
        } else {
            0.0
        };
        let order_target = (if task.is_pair { 2.5 } else { 0.0 })
            + (if feat[1] > 0.5 { 1.2 } else { 0.0 })
            + open_pen
            + ov_pen
            + 0.6 * detour_pen
            + 0.4 * left_corr_pen
            + 0.3 * via_pen;

        // Good rip-up victims are non-pair, non-fast-lane nets with excess vias/detour.
        let victim_target = if task.is_pair || feat[1] > 0.5 {
            -1.0
        } else {
            (0.5 * via_pen + 0.5 * detour_pen + 0.5 * left_corr_pen - 0.5 * open_pen)
                .clamp(-1.0, 2.0)
        };

        l3a_records.push(L3aTraceRecord {
            net_id: task.net,
            features: feat,
            order_target: round4(order_target),
            victim_target: round4(victim_target),
        });
    }

    // 4. Extract L3b portal graph + oracle congestion & craftsmanship-weighted layer_pref labels.
    let portal_graph = build_l3b_portal_graph(&bare, &space, &guidance, &global.tasks);
    let mut portal_coord_to_node: BTreeMap<(usize, u32), usize> = BTreeMap::new();
    for (ni, &coord) in portal_graph.coords.iter().enumerate() {
        portal_coord_to_node.insert(coord, ni);
    }
    let layer_to_idx: BTreeMap<CopperLayer, usize> = space
        .layers
        .iter()
        .enumerate()
        .map(|(li, ls)| (ls.layer, li))
        .collect();

    let n_portals = portal_graph.node_features.len();
    let mut usage_count = vec![0usize; n_portals];
    let mut clean_usage_score = vec![0.0_f64; n_portals];
    let mut congestion_labels = vec![0.0_f64; n_portals];

    for (tid, path) in &global.paths {
        let Some(task) = global.tasks.get(*tid) else {
            continue;
        };
        let row = row_by_net.get(&task.net);
        let is_clean_net = row.is_some_and(|r| {
            r.open_connections == 0 && !r.left_corridor && r.detour_factor <= 1.35 && r.vias <= 2
        });
        let delta = if is_clean_net {
            0.5 + 0.5 * craftsmanship.craftsmanship_score
        } else {
            -0.5
        };
        for leg in &path.legs {
            for &pid in &leg.portals {
                if let Some(&ni) = portal_coord_to_node.get(&(leg.layer_idx, pid)) {
                    usage_count[ni] += 1;
                    clean_usage_score[ni] += delta;
                }
            }
        }
    }
    for ov in &global.portal_overflows {
        if let Some(&li) = layer_to_idx.get(&ov.layer)
            && let Some(&ni) = portal_coord_to_node.get(&(li, ov.portal_id))
        {
            congestion_labels[ni] = 1.0;
            clean_usage_score[ni] -= 1.0;
        }
    }
    let mut layer_pref_targets = vec![0.0_f64; n_portals];
    for ni in 0..n_portals {
        if congestion_labels[ni] < 1.0 && usage_count[ni] > 0 {
            let cap = portal_graph.node_features[ni][0] * 5.0; // clear_width_mm
            let load = (usage_count[ni] as f64 * 0.4) / cap.max(0.2);
            congestion_labels[ni] = load.clamp(0.0, 0.95);
        }
        if usage_count[ni] > 0 || congestion_labels[ni] > 0.5 {
            let avg = clean_usage_score[ni] / (usage_count[ni].max(1) as f64);
            layer_pref_targets[ni] = round4(avg.clamp(-1.0, 1.0));
        }
        congestion_labels[ni] = round4(congestion_labels[ni]);
    }
    let l3b_record = L3bTraceRecord {
        node_features: portal_graph.node_features,
        edges: portal_graph.edges,
        congestion_labels,
        layer_pref_targets,
    };

    // 5. Extract L4 floorplan graph record when a floorplan is present.
    let l4_record = if !bare.floorplan.is_empty() {
        let fp_graph = build_l4_floorplan_graph(&bare);
        let overflowed = !plan.report.clean_pass
            || !global.portal_overflows.is_empty()
            || !global.via_overflows.is_empty();
        Some(L4TraceRecord {
            node_features: fp_graph.node_features,
            edges: fp_graph.edges,
            overflow_label: if overflowed { 1.0 } else { 0.0 },
            craftsmanship_score: craftsmanship.craftsmanship_score,
        })
    } else {
        None
    };

    // 6. Extract L6 per-round offline-RL records with overflow + craftsmanship reward.
    let mut l6_records = Vec::with_capacity(round_log.len());
    for (idx, rt) in round_log.iter().enumerate() {
        let cur_ov = (rt.overused_portals + rt.overused_vias + rt.unrouted_count * 5) as f64;
        let prev_ov = if idx > 0 {
            let p = &round_log[idx - 1];
            (p.overused_portals + p.overused_vias + p.unrouted_count * 5) as f64
        } else {
            cur_ov + 1.0
        };
        let ov_improve = (prev_ov - cur_ov) / (prev_ov.max(1.0));
        let terminal_bonus = if idx + 1 == round_log.len() {
            let clean_bonus = if plan.report.clean_pass { 1.0 } else { -0.5 };
            let via_pen = -0.02 * (craftsmanship.via_count as f64);
            clean_bonus + 0.8 * craftsmanship.craftsmanship_score + via_pen
        } else {
            0.0
        };
        let reward = round4((ov_improve + terminal_bonus).clamp(-3.0, 3.0));
        l6_records.push(L6TraceRecord {
            round: rt.round,
            state: rt.state,
            action: rt.action.as_array(),
            reward,
        });
    }

    Ok(TraceBundle {
        board_id,
        stackup_layers: bare.stackup.copper.len(),
        difficulty,
        clean_pass: plan.report.clean_pass,
        drc_new: plan.report.findings_new.len(),
        open_connections: plan.report.open_connections,
        total_vias: plan.report.total_vias,
        total_length_mm: plan.report.total_length_mm,
        craftsmanship,
        l3a_records,
        l3b_record,
        l4_record,
        l6_records,
    })
}

// ---------------------------------------------------------------------------
// Internal board & floorplan construction helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct PartHandle {
    component: DefinitionId,
    symbol: DefinitionId,
    binding: DefinitionId,
    footprint: DefinitionId,
    terminals: usize,
}

struct BoardBuilder {
    project: Project,
    parts: Vec<PartHandle>,
    part_pin_local_pos: Vec<Vec<Point>>,
    instance_part: BTreeMap<Id, usize>,
    instance_occ_pos: BTreeMap<Id, Point>,
    net_endpoints: BTreeMap<String, Vec<Endpoint>>,
    next_occ_col: usize,
}

impl BoardBuilder {
    fn new(name: String, board_size: Point, stackup: Stackup, profile: RuleProfile) -> Self {
        let mut project = Project::new(&NewBoard {
            size: board_size,
            stackup,
        });
        project.name = name;
        project.board_shape = BoardShape::Rectangle;
        project.rules = ProjectRules {
            profile: Some(profile),
            ..ProjectRules::default()
        };
        Self {
            project,
            parts: Vec::new(),
            part_pin_local_pos: Vec::new(),
            instance_part: BTreeMap::new(),
            instance_occ_pos: BTreeMap::new(),
            net_endpoints: BTreeMap::new(),
            next_occ_col: 0,
        }
    }

    fn alloc_id(&mut self) -> Id {
        let id = self.project.next_id;
        self.project.next_id += 1;
        id
    }

    fn alloc_definition_id(&mut self) -> DefinitionId {
        let id = self.project.next_definition_id;
        self.project.next_definition_id += 1;
        DefinitionId(id)
    }

    fn terminal_count(&self, part_idx: usize) -> usize {
        self.parts.get(part_idx).map_or(0, |p| p.terminals)
    }

    fn register_part(
        &mut self,
        name: &str,
        prefix: &str,
        pad_positions: &[Point],
        pad_size: Point,
        envelope: [f64; 3],
    ) -> Result<usize> {
        let sized: Vec<(Point, Point)> = pad_positions.iter().map(|&p| (p, pad_size)).collect();
        self.register_part_sized(name, prefix, &sized, envelope)
    }

    fn register_part_sized(
        &mut self,
        name: &str,
        prefix: &str,
        pad_specs: &[(Point, Point)],
        envelope: [f64; 3],
    ) -> Result<usize> {
        let comp_id = self.alloc_definition_id();
        let sym_id = self.alloc_definition_id();
        let pkg_id = self.alloc_definition_id();
        let fp_id = self.alloc_definition_id();
        let bind_id = self.alloc_definition_id();

        let n = pad_specs.len();
        let meta = |label: &str| DefinitionMeta {
            name: label.into(),
            description: String::new(),
            provenance: "Synthetic L0 benchmark motif part".into(),
        };

        let mut terminals = Vec::with_capacity(n);
        let mut pkg_terminals = Vec::with_capacity(n);
        let mut mappings = Vec::with_capacity(n);
        let mut pads = Vec::with_capacity(n);
        let mut sym_pins = Vec::with_capacity(n);
        let mut local_pin_positions = Vec::with_capacity(n);

        let body_half_h = ((n as f64) * 1.27 + 2.54).max(3.81);
        let body = Bounds {
            min: [-5.08, -body_half_h],
            max: [5.08, body_half_h],
        };

        for (i, &(pos, pad_size)) in pad_specs.iter().enumerate() {
            let tid = TerminalId((i + 1) as u32);
            let ptid = PackageTerminalId((i + 1) as u32);
            let pid = PadId((i + 1) as u32);
            let fid = FunctionId((n + i + 1) as u32);

            terminals.push(Terminal {
                id: tid,
                name: format!("{}", i + 1),
                class: passive_terminal_class(fid)?,
                note: None,
            });
            pkg_terminals.push(PackageTerminal {
                id: ptid,
                designation: format!("{}", i + 1),
            });
            mappings.push(TerminalMap {
                package_terminal: ptid,
                terminal: tid,
                pin_delay: None,
            });
            pads.push(Pad::smd_rect_mm(
                pid,
                ptid,
                format!("{}", i + 1),
                pos,
                pad_size,
            )?);

            let on_left = i < n.div_ceil(2);
            let row = if on_left { i } else { i - n.div_ceil(2) };
            let px = if on_left { -10.16 } else { 10.16 };
            let py = body_half_h - 2.54 - (row as f64) * 2.54;
            let pin_pos = [px, py];
            local_pin_positions.push(pin_pos);
            let mut pin = graphics::pin_toward(tid, pin_pos, body)?;
            pin.name.visible = false;
            sym_pins.push(pin);
        }

        let component = ComponentDefinition {
            assembly: Default::default(),
            ties: Default::default(),
            pin_rules: Vec::new(),
            marking: None,
            review: None,
            value_template: None,
            next_local: (2 * n + 2) as u32,
            designator_prefix: prefix.into(),
            terminals,
            resources: Vec::new(),
            constraints: Vec::new(),
            representations: vec![SymbolRef::new(sym_id, Revision::FIRST)],
            implementations: vec![BindingRef::new(bind_id, Revision::FIRST)],
            fields: Vec::new(),
            sim_models: Vec::new(),
            thermal: None,
        };

        let symbol = SymbolDefinition {
            component: comp_id,
            next_local: 5,
            pin_text_height_nm: PIN_TEXT_HEIGHT,
            units: vec![Unit {
                id: UnitId(1),
                label: "A".into(),
                graphics: vec![
                    graphics::body_rect(GraphicId(2), body)?,
                    graphics::text(
                        GraphicId(3),
                        TextContent::Designator,
                        [0.0, body.max[1] + 0.8],
                        Justify {
                            h: HAlign::Center,
                            v: VAlign::Bottom,
                        },
                    )?,
                    graphics::text(
                        GraphicId(4),
                        TextContent::ComponentName,
                        [0.0, body.min[1] - 0.8],
                        Justify {
                            h: HAlign::Center,
                            v: VAlign::Top,
                        },
                    )?,
                ],
                pins: sym_pins,
            }],
        };

        let package = PackageDefinition {
            next_local: (n + 1) as u32,
            terminals: pkg_terminals,
            envelope_nm: envelope.map(nm_mm),
            max_envelope_nm: None,
            mid_mount_depth_nm: None,
            model: PackageModel::default(),
            placement: ModelPlacement {
                translation_nm: [Nm::ZERO, Nm::ZERO, nm_mm(0.01)],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            mechanical: None,
            datums: Vec::new(),
            ports: Vec::new(),
            leads: Vec::new(),
            joints: None,
        };

        let footprint = FootprintDefinition {
            package: PackageRef::new(pkg_id, Revision::FIRST),
            next_local: (n + 2) as u32,
            pads,
            ..FootprintDefinition::default()
        };

        let binding = BindingDefinition {
            component: comp_id,
            package: PackageRef::new(pkg_id, Revision::FIRST),
            mappings,
            footprints: vec![FootprintRef::new(fp_id, Revision::FIRST)],
            unavailable: Vec::new(),
            swap_groups: Vec::new(),
        };

        self.project.library.components.push(Published {
            id: comp_id,
            revision: Revision::FIRST,
            meta: meta(name),
            definition: component,
        });
        self.project.library.symbols.push(Published {
            id: sym_id,
            revision: Revision::FIRST,
            meta: meta(&format!("{name} symbol")),
            definition: symbol,
        });
        self.project.library.packages.push(Published {
            id: pkg_id,
            revision: Revision::FIRST,
            meta: meta(&format!("{name} package")),
            definition: package,
        });
        self.project.library.footprints.push(Published {
            id: fp_id,
            revision: Revision::FIRST,
            meta: meta(&format!("{name} footprint")),
            definition: footprint,
        });
        self.project.library.bindings.push(Published {
            id: bind_id,
            revision: Revision::FIRST,
            meta: meta(&format!("{name} binding")),
            definition: binding,
        });

        let handle_idx = self.parts.len();
        self.parts.push(PartHandle {
            component: comp_id,
            symbol: sym_id,
            binding: bind_id,
            footprint: fp_id,
            terminals: n,
        });
        self.part_pin_local_pos.push(local_pin_positions);
        Ok(handle_idx)
    }

    fn place_instance(
        &mut self,
        part_idx: usize,
        designator: &str,
        board_pos: Point,
        rotation_deg: f64,
        layer: Layer,
    ) -> Result<Id> {
        let Some(&handle) = self.parts.get(part_idx) else {
            return Err(Error::Invalid("unknown synthetic part index".into()));
        };
        let inst_id = self.alloc_id();
        let occ_id = self.alloc_id();

        self.project.instances.push(ComponentInstance {
            ties: BTreeMap::new(),
            id: inst_id,
            component: ComponentRef::new(handle.component, Revision::FIRST),
            designator: designator.into(),
            properties: Default::default(),
            representation: handle.symbol,
            physical: Some(PhysicalChoice {
                binding: handle.binding,
                footprint: handle.footprint,
            }),
            unused_units: BTreeSet::new(),
            no_connect: BTreeSet::new(),
            functions: Default::default(),
            part: None,
            pin_config: BTreeMap::new(),
            marking: Default::default(),
            text_placements: BTreeMap::new(),
            board_only: false,
            population: Default::default(),
            bom_excluded: false,
            placement_excluded: false,
            companion_of: None,
            alternates: Vec::new(),
        });

        // Place each schematic symbol in its own non-overlapping grid cell.
        let col = self.next_occ_col % 5;
        let row = self.next_occ_col / 5;
        self.next_occ_col += 1;
        let occ_pt = [40.0 + (col as f64) * 50.0, 40.0 + (row as f64) * 60.0];
        let occ_pos_nm = PointNm::from_mm_f64_rounded(occ_pt)?;

        self.project.occurrences.push(SymbolOccurrence {
            id: occ_id,
            sheet: SheetId::FIRST,
            instance: inst_id,
            unit: UnitId(1),
            position: occ_pos_nm,
            rotation: Rotation::default(),
            mirror: false,
        });

        self.project.placements.push(Placement {
            instance: inst_id,
            position: PointNm::from_mm_f64_rounded(board_pos)?,
            rotation_mdeg: Angle::from_degrees_f64_rounded(rotation_deg)?,
            layer,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });

        self.instance_part.insert(inst_id, part_idx);
        self.instance_occ_pos.insert(inst_id, occ_pt);
        Ok(inst_id)
    }

    fn connect_net(&mut self, net_name: &str, instance: Id, terminal: TerminalId) {
        let ep = Endpoint { instance, terminal };
        // Remove terminal from any earlier net so every terminal has at most one net.
        for list in self.net_endpoints.values_mut() {
            list.retain(|e| *e != ep);
        }
        self.net_endpoints
            .entry(net_name.into())
            .or_default()
            .push(ep);
    }

    fn finish(mut self) -> Result<(Project, BTreeMap<String, Id>)> {
        // Assign every unconnected terminal to its own singleton auto-named net.
        let mut covered: BTreeSet<Endpoint> = BTreeSet::new();
        for eps in self.net_endpoints.values() {
            covered.extend(eps.iter().copied());
        }

        let mut net_ids: BTreeMap<String, Id> = BTreeMap::new();
        let net_entries: Vec<(String, Vec<Endpoint>)> = std::mem::take(&mut self.net_endpoints)
            .into_iter()
            .filter(|(_, eps)| !eps.is_empty())
            .collect();

        for (name, mut eps) in net_entries {
            eps.sort();
            eps.dedup();
            let net_id = self.project.next_net;
            self.project.next_net += 1;

            // Attach a Global label + zero-corner wire to every terminal of this named net.
            for &ep in &eps {
                let pin_pt = self.pin_world_pos(ep);
                let label_id = self.alloc_id();
                let wire_id = self.alloc_id();
                let label_pt = PointNm::from_mm_f64_rounded([pin_pt[0] + 2.54, pin_pt[1]])?;
                self.project.labels.push(Label {
                    id: label_id,
                    sheet: SheetId::FIRST,
                    name: name.clone(),
                    kind: LabelKind::Global {
                        shape: PortShape::default(),
                    },
                    position: label_pt,
                    rotation: Rotation::default(),
                    manual: false,
                    bus: None,
                });
                self.project.wires.push(Wire {
                    id: wire_id,
                    sheet: SheetId::FIRST,
                    from: WireEnd::Terminal(ep),
                    to: WireEnd::Label(LabelRef { label: label_id }),
                    corners: Vec::new(),
                });
            }

            self.project.nets.push(Net {
                id: net_id,
                name: name.clone(),
                terminals: eps,
            });
            net_ids.insert(name, net_id);
        }

        // Add singleton nets for any remaining terminals so `nets::validate` passes.
        let instances: Vec<(Id, usize)> = self
            .instance_part
            .iter()
            .map(|(&inst, &p)| (inst, self.terminal_count(p)))
            .collect();
        for (inst, count) in instances {
            for t in 1..=count {
                let ep = Endpoint {
                    instance: inst,
                    terminal: TerminalId(t as u32),
                };
                if covered.contains(&ep) {
                    continue;
                }
                let net_id = self.project.next_net;
                self.project.next_net += 1;
                self.project.nets.push(Net {
                    id: net_id,
                    name: format!("N{net_id}"),
                    terminals: vec![ep],
                });
            }
        }

        Ok((self.project, net_ids))
    }

    fn pin_world_pos(&self, ep: Endpoint) -> Point {
        let base = self
            .instance_occ_pos
            .get(&ep.instance)
            .copied()
            .unwrap_or([0.0, 0.0]);
        let local = self
            .instance_part
            .get(&ep.instance)
            .and_then(|&pi| self.part_pin_local_pos.get(pi))
            .and_then(|pins| pins.get((ep.terminal.0 as usize).saturating_sub(1)))
            .copied()
            .unwrap_or([0.0, 0.0]);
        [base[0] + local[0], base[1] + local[1]]
    }
}

fn build_stackup(kind: StackupKind) -> Stackup {
    let foil = |um: f64, plane: bool| CopperFoil {
        thickness_nm: Nm::from_um_f64_rounded(um).unwrap_or(Nm::ZERO),
        plane,
    };
    let diel = |dkind: DielectricKind, mm: f64| Dielectric {
        kind: dkind,
        thickness_nm: nm_mm(mm),
        glass: GlassStyle::Style2116,
        dk: Some(4.2),
        df: None,
        sheets: Vec::new(),
    };
    let (copper, dielectrics) = match kind {
        StackupKind::TwoLayer => (
            vec![foil(35.0, false), foil(35.0, false)],
            vec![diel(DielectricKind::Core, 1.5)],
        ),
        StackupKind::FourLayer => (
            vec![
                foil(35.0, false),
                foil(17.5, true),
                foil(17.5, true),
                foil(35.0, false),
            ],
            vec![
                diel(DielectricKind::Prepreg, 0.2),
                diel(DielectricKind::Core, 1.06),
                diel(DielectricKind::Prepreg, 0.2),
            ],
        ),
        StackupKind::SixLayer => (
            vec![
                foil(35.0, false),
                foil(17.5, true),
                foil(17.5, false),
                foil(17.5, false),
                foil(17.5, true),
                foil(35.0, false),
            ],
            vec![
                diel(DielectricKind::Prepreg, 0.15),
                diel(DielectricKind::Core, 0.35),
                diel(DielectricKind::Prepreg, 0.45),
                diel(DielectricKind::Core, 0.35),
                diel(DielectricKind::Prepreg, 0.15),
            ],
        ),
        StackupKind::EightLayer => (
            vec![
                foil(35.0, false),
                foil(17.5, true),
                foil(17.5, false),
                foil(17.5, true),
                foil(17.5, true),
                foil(17.5, false),
                foil(17.5, true),
                foil(35.0, false),
            ],
            vec![
                diel(DielectricKind::Prepreg, 0.12),
                diel(DielectricKind::Core, 0.2),
                diel(DielectricKind::Prepreg, 0.2),
                diel(DielectricKind::Core, 0.32),
                diel(DielectricKind::Prepreg, 0.2),
                diel(DielectricKind::Core, 0.2),
                diel(DielectricKind::Prepreg, 0.12),
            ],
        ),
    };
    Stackup {
        copper,
        dielectrics,
        barrel_plating: Some(BarrelPlating {
            wall_nm: nm_mm(0.025),
            source: "Synthetic benchmark stackup".into(),
            assumed: true,
        }),
        mask_top: true,
        mask_bottom: true,
        mask_nm: Nm::from_um_f64_rounded(20.0).unwrap_or(Nm::ZERO),
        mask_laminate_nm: nm_mm(0.025),
        silkscreen_top: true,
        silkscreen_bottom: true,
        zones: Vec::new(),
        bend_lines: Vec::new(),
        dk_estimates: Default::default(),
        picked: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_synth_floorplan(
    next_id: &mut Id,
    config: SynthBoardConfig,
    board_size: Point,
    mcu_pos: Point,
    conn_pos: Point,
    hdr_pos: Point,
    ldo_inst: Id,
    mcu_inst: Id,
    dp_ids: &[DiffPairId],
    bus_net_names: &[String],
    net_ids: &BTreeMap<String, Id>,
) -> Floorplan {
    let mut fp = Floorplan::default();
    let mut alloc = || {
        let id = *next_id;
        *next_id += 1;
        id
    };

    // Non-overlapping Top areas: power island (top-left) and main digital zone.
    let top = fp.layer_mut(CopperLayer::Top);
    let _pwr_area = add_rect_plan_area(
        top,
        &mut alloc,
        "power_island",
        [2.0, board_size[1] - 14.0],
        [16.0, board_size[1] - 2.0],
        vec![AreaUse::Parts, AreaUse::Routing],
        AreaMembers {
            parts: vec![ldo_inst],
            blocks: Vec::new(),
            nets: net_ids.get("+3V3").copied().into_iter().collect(),
            groups: Vec::new(),
        },
        None,
    );
    let _mcu_area = add_rect_plan_area(
        top,
        &mut alloc,
        "digital_core",
        [17.0, 4.0],
        [board_size[0] - 4.0, board_size[1] - 4.0],
        vec![AreaUse::Parts, AreaUse::Routing],
        AreaMembers {
            parts: vec![mcu_inst],
            blocks: Vec::new(),
            nets: Vec::new(),
            groups: Vec::new(),
        },
        None,
    );
    if matches!(
        config.stackup,
        StackupKind::SixLayer | StackupKind::EightLayer
    ) {
        let _quiet_area = add_rect_plan_area(
            top,
            &mut alloc,
            "analog_quiet",
            [2.0, 2.0],
            [15.0, 12.0],
            vec![AreaUse::Quiet],
            AreaMembers::default(),
            None,
        );
    }

    // Fast-lane corridor for diff pairs (edge connector -> MCU).
    if let Some(&first_dp) = dp_ids.first() {
        let cid = alloc();
        let ref_layer = if config.stackup == StackupKind::TwoLayer {
            Some(CopperLayer::Bottom)
        } else {
            Some(CopperLayer::Inner(1))
        };
        top.corridors.push(PlanCorridor {
            id: cid,
            name: "usb_fast_lane".into(),
            net_groups: vec![CorridorNetGroup::DiffPair { pair: first_dp }],
            spine: vec![point_nm(conn_pos), point_nm([mcu_pos[0] - 4.0, mcu_pos[1]])],
            width_nm: nm_mm(3.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: ref_layer,
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: true,
            rationale: None,
        });
    }

    // Parallel / SPI bus corridor (MCU -> right header).
    let bus_groups: Vec<CorridorNetGroup> = bus_net_names
        .iter()
        .filter_map(|name| net_ids.get(name).copied())
        .map(|net| CorridorNetGroup::Net { net })
        .collect();
    if !bus_groups.is_empty() {
        let bus_layer = match config.stackup {
            StackupKind::SixLayer | StackupKind::EightLayer => CopperLayer::Inner(2),
            _ => CopperLayer::Top,
        };
        let cid = alloc();
        let lm = fp.layer_mut(bus_layer);
        lm.corridors.push(PlanCorridor {
            id: cid,
            name: "data_bus".into(),
            net_groups: bus_groups,
            spine: vec![
                point_nm([mcu_pos[0] + 4.0, mcu_pos[1]]),
                point_nm([hdr_pos[0] - 1.0, hdr_pos[1]]),
            ],
            width_nm: nm_mm(match config.difficulty {
                DifficultyGrade::Easy => 6.0,
                DifficultyGrade::Medium => 5.0,
                DifficultyGrade::Dense => 4.0,
                DifficultyGrade::Congested => 3.2,
            }),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: if config.stackup == StackupKind::TwoLayer {
                None
            } else {
                Some(CopperLayer::Inner(1))
            },
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: false,
            rationale: None,
        });
    }

    // PowerRailPlan for +3V3 rail.
    if let Some(&pwr_net) = net_ids.get("+3V3") {
        let carrier = match config.stackup {
            StackupKind::TwoLayer => PowerCarrier::Track {
                width_nm: nm_mm(0.5),
                layer: CopperLayer::Top,
            },
            StackupKind::FourLayer => PowerCarrier::Plane {
                layer: CopperLayer::Inner(2),
            },
            StackupKind::SixLayer => PowerCarrier::Plane {
                layer: CopperLayer::Inner(4),
            },
            StackupKind::EightLayer => PowerCarrier::Plane {
                layer: CopperLayer::Inner(3),
            },
        };
        fp.power.push(PowerRailPlan {
            net: pwr_net,
            source_instance: Some(ldo_inst),
            voltage_mv: Some(3300),
            loads: vec![PowerLoad {
                instance: mcu_inst,
                current_ua: Some(250_000),
                note: "MCU core".into(),
            }],
            branches: vec![PowerBranch {
                name: "main_3v3".into(),
                from: "U2".into(),
                to: "U1".into(),
                current_ua: Some(250_000),
                carrier,
                via_count: Some(2),
                rationale: None,
            }],
            return_net: net_ids.get("GND").copied(),
            tie_instances: Vec::new(),
            rationale: None,
        });
    }

    fp.sort_in_place();
    fp
}

#[allow(clippy::too_many_arguments)]
fn add_rect_plan_area(
    lm: &mut LayerMap,
    alloc: &mut impl FnMut() -> Id,
    name: &str,
    min: Point,
    max: Point,
    uses: Vec<AreaUse>,
    members: AreaMembers,
    pour_net: Option<Id>,
) -> Id {
    let c0 = alloc();
    let c1 = alloc();
    let c2 = alloc();
    let c3 = alloc();
    for (id, pt) in [
        (c0, [min[0], min[1]]),
        (c1, [max[0], min[1]]),
        (c2, [max[0], max[1]]),
        (c3, [min[0], max[1]]),
    ] {
        lm.corners.push(PlanCorner {
            id,
            position: CornerPosition::Free { at: point_nm(pt) },
        });
    }
    let e0 = alloc();
    let e1 = alloc();
    let e2 = alloc();
    let e3 = alloc();
    for (id, start, end) in [(e0, c0, c1), (e1, c1, c2), (e2, c2, c3), (e3, c3, c0)] {
        lm.edges.push(PlanEdge {
            id,
            start,
            end,
            bends: Vec::new(),
            locked: false,
            kind: PlanEdgeKind::Interior,
        });
    }
    let aid = alloc();
    lm.areas.push(PlanArea {
        id: aid,
        name: name.into(),
        boundary: vec![
            OrientedEdge {
                edge: e0,
                reversed: false,
            },
            OrientedEdge {
                edge: e1,
                reversed: false,
            },
            OrientedEdge {
                edge: e2,
                reversed: false,
            },
            OrientedEdge {
                edge: e3,
                reversed: false,
            },
        ],
        holes: Vec::new(),
        uses,
        function: None,
        members,
        pour_net,
        purpose: String::new(),
        rationale: None,
    });
    aid
}

fn qfn_perimeter_pads(
    per_side: usize,
    pitch: f64,
    pad_w: f64,
    pad_l: f64,
) -> (Vec<(Point, Point)>, f64) {
    let span = (per_side as f64 - 1.0) * pitch;
    let half = 0.5 * span + 1.35;
    let mut pads = Vec::with_capacity(per_side * 4);
    // Left side (top to bottom): horizontal fingers [pad_l, pad_w].
    for i in 0..per_side {
        let y = 0.5 * span - (i as f64) * pitch;
        pads.push(([-half, y], [pad_l, pad_w]));
    }
    // Bottom side (left to right): vertical fingers [pad_w, pad_l].
    for i in 0..per_side {
        let x = -0.5 * span + (i as f64) * pitch;
        pads.push(([x, -half], [pad_w, pad_l]));
    }
    // Right side (bottom to top): horizontal fingers [pad_l, pad_w].
    for i in 0..per_side {
        let y = -0.5 * span + (i as f64) * pitch;
        pads.push(([half, y], [pad_l, pad_w]));
    }
    // Top side (right to left): vertical fingers [pad_w, pad_l].
    for i in 0..per_side {
        let x = 0.5 * span - (i as f64) * pitch;
        pads.push(([x, half], [pad_w, pad_l]));
    }
    (pads, half * 2.0 + 1.0)
}

fn bga_grid_pads(side: usize, pitch: f64) -> Vec<Point> {
    let half = 0.5 * (side as f64 - 1.0) * pitch;
    let mut pads = Vec::with_capacity(side * side);
    for r in 0..side {
        for c in 0..side {
            pads.push([-half + (c as f64) * pitch, half - (r as f64) * pitch]);
        }
    }
    pads
}

fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
    Outline {
        start: point_nm([x0, y0]),
        segments: vec![
            Segment::Line {
                to: point_nm([x1, y0]),
            },
            Segment::Line {
                to: point_nm([x1, y1]),
            },
            Segment::Line {
                to: point_nm([x0, y1]),
            },
            Segment::Line {
                to: point_nm([x0, y0]),
            },
        ],
    }
}

fn nm_mm(mm: f64) -> Nm {
    Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
}

fn point_nm(p: Point) -> PointNm {
    PointNm::from_mm_f64_rounded(p).unwrap_or_default()
}

fn euclid_sq(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    dx * dx + dy * dy
}

fn seg_to_seg_distance(a1: Point, a2: Point, b1: Point, b2: Point) -> f64 {
    segment_distance(a1, b1, b2)
        .min(segment_distance(a2, b1, b2))
        .min(segment_distance(b1, a1, a2))
        .min(segment_distance(b2, a1, a2))
}

fn passive_terminal_class(fid: FunctionId) -> Result<TerminalClass> {
    serde_json::from_value(serde_json::json!({
        "electrical": {
            "functions": [{
                "id": fid.0,
                "label": "Passive",
                "direction": "passive",
                "signal": "unspecified",
                "drive": "none",
                "resource_role": null
            }],
            "design_default": null
        }
    }))
    .map_err(|e| Error::Invalid(format!("failed to construct passive terminal class: {e}")))
}

fn round4(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synth_boards_validate_cleanly_across_2l_4l_6l_8l_and_are_deterministic() {
        for &stackup in &StackupKind::ALL {
            for &difficulty in &[DifficultyGrade::Easy, DifficultyGrade::Medium] {
                let cfg = SynthBoardConfig {
                    seed: 42,
                    stackup,
                    difficulty,
                };
                let p1 = generate_synth_board(cfg);
                assert!(
                    p1.is_ok(),
                    "failed to generate {} {}: {p1:?}",
                    stackup.label(),
                    difficulty.label()
                );
                let p2 = generate_synth_board(cfg);
                assert!(p2.is_ok());
                if let (Ok(proj1), Ok(proj2)) = (p1, p2) {
                    assert_eq!(
                        proj1.stackup.copper.len(),
                        stackup.layer_count(),
                        "stackup layer count mismatch"
                    );
                    assert_eq!(proj1.placements, proj2.placements);
                    assert_eq!(proj1.nets, proj2.nets);
                    assert_eq!(proj1.floorplan, proj2.floorplan);
                    let valid = crate::validate::project(&proj1);
                    assert!(
                        valid.is_ok(),
                        "validate::project failed for {} {}: {valid:?}",
                        stackup.label(),
                        difficulty.label()
                    );
                }
            }
        }
    }

    #[test]
    fn synth_2l_and_4l_boards_route_cleanly_with_zero_new_drc_and_export_l1_trace() {
        let profile = RoutingProfile::default();
        for &stackup in &[StackupKind::TwoLayer, StackupKind::FourLayer] {
            let cfg = SynthBoardConfig {
                seed: 7,
                stackup,
                difficulty: DifficultyGrade::Easy,
            };
            let proj_res = generate_synth_board(cfg);
            assert!(
                proj_res.is_ok(),
                "failed to generate synth board: {proj_res:?}"
            );
            let Ok(proj) = proj_res else {
                return;
            };
            let trace = extract_trace_record(
                cfg.board_id(),
                cfg.difficulty.label().into(),
                &proj,
                &profile,
            );
            assert!(trace.is_ok(), "extract_trace_record failed: {trace:?}");
            if let Ok(bundle) = trace {
                assert_eq!(bundle.stackup_layers, stackup.layer_count());
                assert_eq!(bundle.drc_new, 0, "expected 0 new DRC findings");
                assert!(
                    !bundle.l3a_records.is_empty(),
                    "expected non-empty L3a trace records"
                );
                assert!(
                    !bundle.l3b_record.node_features.is_empty(),
                    "expected non-empty L3b portal graph"
                );
                assert!(bundle.l4_record.is_some(), "expected L4 floorplan record");
                assert!(
                    !bundle.l6_records.is_empty(),
                    "expected non-empty L6 round records"
                );
                assert!(
                    (0.0..=1.0).contains(&bundle.craftsmanship.craftsmanship_score),
                    "craftsmanship_score out of range"
                );
                // Verify JSONL round-trip.
                let json = serde_json::to_string(&bundle);
                assert!(json.is_ok());
                if let Ok(line) = json {
                    let parsed: std::result::Result<TraceBundle, _> = serde_json::from_str(&line);
                    assert_eq!(parsed.ok(), Some(bundle));
                }
            }
        }
    }

    #[test]
    fn apply_plan_to_clone_applies_pin_swaps_before_copper_edits()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::Engine;
        use crate::layout::pin_swap::{PinSwapPair, PinSwapRequest, PinSwapScope};
        use crate::layout::several::Objects;
        use crate::layout::{RouteEditSet, RouteRequest};
        use crate::library::{SwapGroup, SwapGroupSource};

        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        // Declare terminals 1 and 2 swappable on the demo resistor binding.
        let binding = project
            .library
            .bindings
            .iter_mut()
            .next()
            .ok_or("demo project missing binding")?;
        binding.definition.swap_groups.push(SwapGroup {
            name: "RES_PINS".into(),
            terminals: vec![TerminalId(1), TerminalId(2)],
            source: SwapGroupSource::Declared,
        });

        let r1 = project
            .instances
            .first()
            .ok_or("demo project missing first instance")?
            .id;
        let ep1 = Endpoint {
            instance: r1,
            terminal: TerminalId(1),
        };
        let ep2 = Endpoint {
            instance: r1,
            terminal: TerminalId(2),
        };
        let net_id = project
            .net_of(ep2)
            .ok_or("expected R1 terminal 2 to belong to a net")?
            .id;
        // Detach terminal 1 from any net so the test exercises swapping a
        // connected terminal (2) with an unconnected terminal (1) cleanly.
        for net in &mut project.nets {
            net.terminals.retain(|ep| *ep != ep1);
        }
        assert!(project.net_of(ep1).is_none());

        // Add a pre-swap unlocked track on `net_id`; applying the pin swap must
        // unroute it before applying `plan.edits.add`.
        project.tracks.push(Track {
            id: 99_500,
            net: net_id,
            start: point_nm([8.0, 8.0]),
            end: point_nm([16.0, 8.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        let plan = AutoroutePlan {
            pin_swaps: vec![PinSwapRequest {
                instance: r1,
                scope: PinSwapScope::DeclaredGroup("RES_PINS".into()),
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(2),
                }],
                allow_strapping: false,
            }],
            removed_vias: Objects::default(),
            edits: RouteEditSet {
                add: vec![RouteRequest {
                    net: net_id,
                    start: [7.0, 8.0],
                    end: [15.0, 8.0],
                    width: 0.25,
                    layer: CopperLayer::Top,
                }],
                ..Default::default()
            },
            refill_pours: false,
            report: AutorouteReport {
                clean_pass: true,
                profile: "default".into(),
                nets_total: 1,
                nets_routed: 1,
                nets_open: 0,
                open_connections: 0,
                tracks_added: 1,
                vias_added: 0,
                total_tracks: 1,
                total_vias: 0,
                total_length_mm: 8.0,
                negotiation_rounds: 0,
                ripup_rounds: 0,
                nets: Vec::new(),
                cuts: Vec::new(),
                findings_new: Vec::new(),
                findings_resolved: 0,
                summary_lines: Vec::new(),
                diagnostics: None,
                prior_backend: None,
                prior_infer_ms: None,
                prior_nets: None,
                stage_grades: Vec::new(),
                pin_swaps_applied: Vec::new(),
            },
        };

        let routed = apply_plan_to_clone(&project, &plan);
        assert_eq!(
            routed.net_of(ep1).map(|n| n.id),
            Some(net_id),
            "apply_plan_to_clone must reflect plan.pin_swaps on terminal 1"
        );
        assert!(
            routed.net_of(ep2).is_none(),
            "apply_plan_to_clone must move net off swapped terminal 2"
        );
        assert!(
            !routed.tracks.iter().any(|t| t.id == 99_500),
            "pin swap must unroute stale pre-swap copper before plan.edits are applied"
        );
        assert_eq!(
            routed.tracks.len(),
            1,
            "new routed track from plan.edits.add must be present after pin swap"
        );
        Ok(())
    }
}
