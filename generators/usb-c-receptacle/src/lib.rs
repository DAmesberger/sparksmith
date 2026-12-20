//! The USB Type-C receptacle generator: parametric 16-pin (USB 2.0 / Power)
//! and 24-pin (Full-Feature USB 3.x) SMD, hybrid (SMD signal + THT shield),
//! and through-hole DIP USB Type-C receptacles, as a symbol, package,
//! footprint, and photorealistic 3D model.
//!
//! Frame: x = 0 is the connector centre line, y = 0 is the shell centre
//! (mating face at −depth/2 facing −y, rear solder tails toward +y), z = 0 is
//! the seating plane.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT, UP};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::ports::{self, PanelIoSpec};
use sparksmith_generator_sdk::units::{MM, UM, div_round, mm_text};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Component, Description, Direction, Effect, Fill, Footprint,
    Generation, Grammar, Graphic, Hole, HoleShape, Keying, Lead, MatingPort, Opening, Package,
    PackageGeometry, Pad, PadShape, Param, ParamType, ParamValue, PartOffer, PortContact,
    PortGender, Preset, Primitive, Problem, Request, Rule, Scope, Side, Symbol, SymbolPin,
    Terminal,
};
use sparksmith_generator_sdk::{Generator, export_generator};

const PRESETS: &str = include_str!("../presets.json");

const VERSION: u32 = 2;

const OPENING_W_NM: i64 = 8_340_000;
const OPENING_H_NM: i64 = 2_560_000;
const SHELL_T_NM: i64 = 300_000;
const PIN_ONE_DOT_RADIUS_NM: i64 = 180_000;

/// 16-pin single-row SMD pad order (left to right along x): key, signal name, power-width flag.
const USB16_SINGLE_PINS: [(&str, &str, bool); 12] = [
    ("A1B12", "GND", true),
    ("A4B9", "VBUS", true),
    ("B8", "SBU2", false),
    ("A5", "CC1", false),
    ("B7", "DN2", false),
    ("A6", "DP1", false),
    ("A7", "DN1", false),
    ("B6", "DP2", false),
    ("A8", "SBU1", false),
    ("B5", "CC2", false),
    ("B4A9", "VBUS", true),
    ("B1A12", "GND", true),
];

/// 16-pin dual-row THT pins (GCT USB4085): Row A (rear) and Row B (front), left to right.
const USB16_ROW_A: [(&str, &str); 8] = [
    ("A1", "GND"),
    ("A4", "VBUS"),
    ("A5", "CC1"),
    ("A6", "DP1"),
    ("A7", "DN1"),
    ("A8", "SBU1"),
    ("A9", "VBUS"),
    ("A12", "GND"),
];
const USB16_ROW_B: [(&str, &str); 8] = [
    ("B12", "GND"),
    ("B9", "VBUS"),
    ("B8", "SBU2"),
    ("B7", "DN2"),
    ("B6", "DP2"),
    ("B5", "CC2"),
    ("B4", "VBUS"),
    ("B1", "GND"),
];

/// 24-pin full-feature dual-row SMD pins: Row A (outer) and Row B (inner), left to right.
const USB24_ROW_A: [(&str, &str); 12] = [
    ("A1", "GND"),
    ("A2", "TX1+"),
    ("A3", "TX1-"),
    ("A4", "VBUS"),
    ("A5", "CC1"),
    ("A6", "DP1"),
    ("A7", "DN1"),
    ("A8", "SBU1"),
    ("A9", "VBUS"),
    ("A10", "RX2-"),
    ("A11", "RX2+"),
    ("A12", "GND"),
];
const USB24_ROW_B: [(&str, &str); 12] = [
    ("B12", "GND"),
    ("B11", "RX1+"),
    ("B10", "RX1-"),
    ("B9", "VBUS"),
    ("B8", "SBU2"),
    ("B7", "DN2"),
    ("B6", "DP2"),
    ("B5", "CC2"),
    ("B4", "VBUS"),
    ("B3", "TX2-"),
    ("B2", "TX2+"),
    ("B1", "GND"),
];

const SHIELD_KEYS: [&str; 4] = ["S1", "S2", "S3", "S4"];

pub struct UsbCReceptacle;

export_generator!(UsbCReceptacle);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Hybrid16,
    Smd16,
    Tht16,
    Hybrid24,
}

fn length(key: &str, label: &str, [min_nm, max_nm]: [i64; 2], default: i64, group: &str) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Length {
            min_nm,
            max_nm,
            step_nm: None,
        },
        default: ParamValue::Int(default),
        group: Some(group.into()),
        context: None,
        ..Param::BLANK
    }
}

fn coord(key: &str, label: &str, default: i64, group: &str) -> Param {
    length(key, label, [-20 * MM, 20 * MM], default, group)
}

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "opening_z",
    "pitch",
    "land_y",
    "row_b_y",
    "land_width",
    "power_land_width",
    "land_length",
    "hole_diameter",
    "shield_x",
    "front_shield_y",
    "rear_shield_y",
    "front_shield_w",
    "front_shield_l",
    "rear_shield_w",
    "rear_shield_l",
    "front_slot_w",
    "front_slot_l",
    "rear_slot_w",
    "rear_slot_l",
    "stake_length",
    "foot_outer_x",
    "peg_x",
    "peg_y",
    "peg_hole",
];

fn description_with(presets: Vec<Preset>) -> Description {
    // Defaults: GCT USB4105-GF-A (16-pin SMD/THT hybrid).
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "style".into(),
            label: "Receptacle style".into(),
            help: Some("16-pin hybrid/SMD/THT or 24-pin full-feature hybrid".into()),
            ty: ParamType::Enum {
                choices: vec![
                    v1::Choice {
                        key: "16p_hybrid".into(),
                        label: "16-pin USB 2.0 SMD/THT hybrid".into(),
                    },
                    v1::Choice {
                        key: "16p_smd".into(),
                        label: "16-pin USB 2.0 pure SMD".into(),
                    },
                    v1::Choice {
                        key: "16p_tht".into(),
                        label: "16-pin USB 2.0 DIP/THT".into(),
                    },
                    v1::Choice {
                        key: "24p_hybrid".into(),
                        label: "24-pin full-feature hybrid".into(),
                    },
                ],
            },
            default: ParamValue::Text("16p_hybrid".into()),
            group: Some("shell".into()),
            context: None,
            ..Param::BLANK
        },
        length(
            "width",
            "Shell width (x)",
            [8_500 * UM, 12 * MM],
            8_940_000,
            "shell",
        ),
        length(
            "depth",
            "Shell depth (y)",
            [6 * MM, 14 * MM],
            7_350_000,
            "shell",
        ),
        length(
            "height",
            "Seated height",
            [2_900 * UM, 6 * MM],
            3_310_000,
            "shell",
        ),
        length(
            "opening_z",
            "Mating opening centre height",
            [1_400 * UM, 4 * MM],
            1_730_000,
            "shell",
        ),
        length(
            "pitch",
            "Signal contact pitch",
            [400 * UM, 1_500 * UM],
            500_000,
            "contacts",
        ),
        coord(
            "land_y",
            "Rear (or single) signal row y",
            3_680_000,
            "lands",
        ),
        coord("row_b_y", "Front signal row y (dual-row)", 0, "lands")
            .visible_when_is("style", &["16p_tht", "24p_hybrid"]),
        length(
            "land_width",
            "Signal land width (or THT pad diameter)",
            [200 * UM, 1_500 * UM],
            300_000,
            "lands",
        ),
        length(
            "power_land_width",
            "Shared VBUS/GND land width (16-pin single-row)",
            [200 * UM, 1_500 * UM],
            600_000,
            "lands",
        )
        .visible_when_is("style", &["16p_hybrid", "16p_smd"]),
        length(
            "land_length",
            "Signal land length (y)",
            [400 * UM, 3 * MM],
            1_050_000,
            "lands",
        ),
        length(
            "hole_diameter",
            "THT signal drill diameter (0 for SMD)",
            [0, MM],
            0,
            "lands",
        )
        .visible_when_is("style", &["16p_tht"]),
        length(
            "shield_x",
            "Shield mount centre |x|",
            [3_800 * UM, 7 * MM],
            4_320_000,
            "shield",
        ),
        coord(
            "front_shield_y",
            "Front shield mount centre y",
            -1_075_000,
            "shield",
        ),
        coord(
            "rear_shield_y",
            "Rear shield mount centre y",
            3_105_000,
            "shield",
        ),
        length(
            "front_shield_w",
            "Front shield pad width (x)",
            [600 * UM, 4 * MM],
            1_000_000,
            "shield",
        ),
        length(
            "front_shield_l",
            "Front shield pad length (y)",
            [800 * UM, 4 * MM],
            1_800_000,
            "shield",
        ),
        length(
            "rear_shield_w",
            "Rear shield pad width (x)",
            [600 * UM, 4 * MM],
            1_000_000,
            "shield",
        ),
        length(
            "rear_shield_l",
            "Rear shield pad length (y)",
            [800 * UM, 4 * MM],
            2_100_000,
            "shield",
        ),
        length(
            "front_slot_w",
            "Front shield slot drill width (0 for SMD)",
            [0, 2 * MM],
            600_000,
            "shield",
        )
        .visible_unless("style", &["16p_smd"]),
        length(
            "front_slot_l",
            "Front shield slot drill length (0 for SMD)",
            [0, 3 * MM],
            1_400_000,
            "shield",
        )
        .visible_unless("style", &["16p_smd"]),
        length(
            "rear_slot_w",
            "Rear shield slot drill width (0 for SMD)",
            [0, 2 * MM],
            600_000,
            "shield",
        )
        .visible_unless("style", &["16p_smd"]),
        length(
            "rear_slot_l",
            "Rear shield slot drill length (0 for SMD)",
            [0, 3 * MM],
            1_700_000,
            "shield",
        )
        .visible_unless("style", &["16p_smd"]),
        length(
            "stake_length",
            "THT shield stake reach below seating plane",
            [0, 4 * MM],
            950_000,
            "shield",
        )
        .visible_unless("style", &["16p_smd"]),
        length(
            "foot_outer_x",
            "Outer shield foot |x| (for SMD feet)",
            [4 * MM, 8 * MM],
            4_470_000,
            "shield",
        )
        .visible_when_is("style", &["16p_smd"]),
        length(
            "peg_x",
            "Locating peg centre |x| (0 for none)",
            [0, 5 * MM],
            2_890_000,
            "pegs",
        )
        .visible_unless("style", &["16p_tht"]),
        coord("peg_y", "Locating peg centre y", 2_605_000, "pegs")
            .visible_unless("style", &["16p_tht"]),
        length(
            "peg_hole",
            "Locating peg NPTH drill diameter (0 for none)",
            [0, 1_500 * UM],
            650_000,
            "pegs",
        )
        .visible_unless("style", &["16p_tht"]),
    ];
    let rules = vec![
        Rule {
            text: "Shell height must accommodate the 2.56 mm mating aperture and sheet wall".into(),
            fields: vec!["height".into(), "opening_z".into()],
        },
        Rule {
            text: "Shield pads and signal lands must not overlap".into(),
            fields: vec![
                "shield_x".into(),
                "front_shield_y".into(),
                "rear_shield_y".into(),
                "land_y".into(),
            ],
        },
    ];
    let offer = PartOffer {
        families: vec!["connector".into(), "usb".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "usb-c receptacle".into(),
                "usb type-c connector".into(),
                "usb-c 16-pin".into(),
                "usb-c 24-pin".into(),
            ],
            examples: vec![
                "usb-c 16-pin receptacle".into(),
                "usb-c 24-pin receptacle".into(),
            ],
        }],
        instance_fields: Vec::new(),
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "usb-c-receptacle".into(),
            version: VERSION,
            title: "USB Type-C receptacles (16-pin & 24-pin)".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make a USB Type-C receptacle".into()),
                params,
                rules,
                presets,
                part: Some(offer),
            }],
            needs: Vec::new(),
        },
        ADVANCED,
    )
}

struct Dims {
    style: Style,
    width: i64,
    depth: i64,
    height: i64,
    opening_z: i64,
    pitch: i64,
    land_y: i64,
    row_b_y: i64,
    land_w: i64,
    power_land_w: i64,
    land_l: i64,
    hole_d: i64,
    shield_x: i64,
    front_shield_y: i64,
    rear_shield_y: i64,
    front_shield_w: i64,
    front_shield_l: i64,
    rear_shield_w: i64,
    rear_shield_l: i64,
    front_slot_w: i64,
    front_slot_l: i64,
    rear_slot_w: i64,
    rear_slot_l: i64,
    stake_length: i64,
    foot_outer_x: i64,
    peg_x: i64,
    peg_y: i64,
    peg_hole: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

impl Dims {
    fn gnd_x(&self) -> i64 {
        // Standard GCT USB4105/USB4110 single-row outer GND offset from 8 inner pins.
        (7 * self.pitch) / 2 + 1_450 * UM
    }
    fn vbus_x(&self) -> i64 {
        (7 * self.pitch) / 2 + 650 * UM
    }
    fn tail_start(&self) -> i64 {
        (self.land_y - half(self.land_l)).min(half(self.depth) - 400 * UM)
    }
    fn tail_end(&self) -> i64 {
        self.land_y + self.land_l * 4 / 10
    }
    fn row_a_start(&self) -> i64 {
        self.land_y - self.land_l * 52 / 100
    }
    fn row_a_end(&self) -> i64 {
        self.land_y + self.land_l * 35 / 100
    }
    fn envelope(&self) -> [i64; 3] {
        let half_x = match self.style {
            Style::Smd16 => half(self.width).max(self.foot_outer_x),
            Style::Hybrid16 | Style::Tht16 | Style::Hybrid24 => {
                half(self.width).max(self.shield_x + half(SHELL_T_NM))
            }
        };
        let half_y = match self.style {
            Style::Hybrid16 | Style::Smd16 => half(self.depth).max(self.tail_end()),
            Style::Tht16 => half(self.depth).max(self.land_y + 90 * UM),
            Style::Hybrid24 => half(self.depth).max(self.row_a_end()),
        };
        [2 * half_x, 2 * half_y, self.height]
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let style = match args.text("style").map_err(one)? {
        "16p_hybrid" => Style::Hybrid16,
        "16p_smd" => Style::Smd16,
        "16p_tht" => Style::Tht16,
        "24p_hybrid" => Style::Hybrid24,
        other => {
            return Err(vec![problem(
                "param.type",
                "style",
                format!("Unknown receptacle style '{other}'."),
            )]);
        }
    };
    let d = Dims {
        style,
        width: int("width")?,
        depth: int("depth")?,
        height: int("height")?,
        opening_z: int("opening_z")?,
        pitch: int("pitch")?,
        land_y: int("land_y")?,
        row_b_y: int("row_b_y")?,
        land_w: int("land_width")?,
        power_land_w: int("power_land_width")?,
        land_l: int("land_length")?,
        hole_d: int("hole_diameter")?,
        shield_x: int("shield_x")?,
        front_shield_y: int("front_shield_y")?,
        rear_shield_y: int("rear_shield_y")?,
        front_shield_w: int("front_shield_w")?,
        front_shield_l: int("front_shield_l")?,
        rear_shield_w: int("rear_shield_w")?,
        rear_shield_l: int("rear_shield_l")?,
        front_slot_w: int("front_slot_w")?,
        front_slot_l: int("front_slot_l")?,
        rear_slot_w: int("rear_slot_w")?,
        rear_slot_l: int("rear_slot_l")?,
        stake_length: int("stake_length")?,
        foot_outer_x: int("foot_outer_x")?,
        peg_x: int("peg_x")?,
        peg_y: int("peg_y")?,
        peg_hole: int("peg_hole")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, message: String| {
        problems.push(problem("param.inconsistent", field, message));
    };
    if d.opening_z + half(OPENING_H_NM) + SHELL_T_NM > d.height + 10 * UM {
        refuse(
            "height",
            format!(
                "Seated height {} is too low for opening_z {} and the 2.56 mm USB-C aperture.",
                mm_text(d.height),
                mm_text(d.opening_z)
            ),
        );
    }
    if d.opening_z < half(OPENING_H_NM) + SHELL_T_NM - 10 * UM {
        refuse(
            "opening_z",
            format!(
                "Mating opening centre {} places the outer shell below the seating plane.",
                mm_text(d.opening_z)
            ),
        );
    }
    if d.rear_shield_y <= d.front_shield_y + half(d.front_shield_l) + half(d.rear_shield_l) {
        refuse(
            "rear_shield_y",
            "Front and rear shield pads overlap along y.".into(),
        );
    }
    match d.style {
        Style::Hybrid16 | Style::Hybrid24 => {
            if d.front_slot_w <= 0
                || d.front_slot_l <= 0
                || d.rear_slot_w <= 0
                || d.rear_slot_l <= 0
            {
                refuse(
                    "front_slot_w",
                    "Hybrid receptacles require positive plated shield slot dimensions.".into(),
                );
            }
            if d.stake_length <= 0 {
                refuse(
                    "stake_length",
                    "Hybrid receptacles require positive THT shield stake length.".into(),
                );
            }
            if d.peg_hole <= 0 || d.peg_x <= 0 {
                refuse(
                    "peg_hole",
                    "Hybrid receptacles require locating peg positions and drill diameter.".into(),
                );
            }
        }
        Style::Smd16 => {
            if d.foot_outer_x <= d.shield_x {
                refuse(
                    "foot_outer_x",
                    "SMD shield foot outer x must reach past the shield pad centre.".into(),
                );
            }
            if d.peg_hole <= 0 || d.peg_x <= 0 {
                refuse(
                    "peg_hole",
                    "Pure-SMD 16-pin receptacles require locating peg positions and drill diameter."
                        .into(),
                );
            }
        }
        Style::Tht16 => {
            if d.hole_d <= 0 || d.hole_d >= d.land_w {
                refuse(
                    "hole_diameter",
                    "THT signal drill diameter must be positive and smaller than pad diameter."
                        .into(),
                );
            }
            if d.land_y <= d.row_b_y + d.land_w {
                refuse(
                    "row_b_y",
                    "Dual-row THT signal rows overlap along y.".into(),
                );
            }
            if d.stake_length <= 0 {
                refuse(
                    "stake_length",
                    "THT receptacles require positive shield stake length.".into(),
                );
            }
        }
    }
    if d.style == Style::Hybrid24 && d.land_y <= d.row_b_y + d.land_l {
        refuse(
            "row_b_y",
            "24-pin dual-row SMD signal rows overlap along y.".into(),
        );
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn signal_pads(d: &Dims) -> Vec<Pad> {
    let smd = |key: &str, at: [i64; 2], size: [i64; 2]| Pad {
        key: key.into(),
        terminal: key.into(),
        shape: PadShape::Rect { size },
        at,
        rot_mdeg: 0,
        side: Side::Top,
        hole: None,
        mask: Opening::Default,
        paste: Opening::Default,
        number: None,
        kind: None,
    };
    match d.style {
        Style::Hybrid16 | Style::Smd16 => {
            let mut out = Vec::with_capacity(12);
            let xs = [
                -d.gnd_x(),
                -d.vbus_x(),
                -(7 * d.pitch) / 2,
                -(5 * d.pitch) / 2,
                -(3 * d.pitch) / 2,
                -d.pitch / 2,
                d.pitch / 2,
                (3 * d.pitch) / 2,
                (5 * d.pitch) / 2,
                (7 * d.pitch) / 2,
                d.vbus_x(),
                d.gnd_x(),
            ];
            for ((key, _, power), x) in USB16_SINGLE_PINS.iter().zip(xs) {
                let w = if *power { d.power_land_w } else { d.land_w };
                out.push(smd(key, [x, d.land_y], [w, d.land_l]));
            }
            out
        }
        Style::Tht16 => {
            let mut out = Vec::with_capacity(16);
            for (row, y) in [(USB16_ROW_A, d.land_y), (USB16_ROW_B, d.row_b_y)] {
                for (k, (key, _)) in row.iter().enumerate() {
                    let k = i64::try_from(k).unwrap_or(0);
                    let x = (2 * k - 7) * d.pitch / 2;
                    out.push(Pad {
                        key: (*key).into(),
                        terminal: (*key).into(),
                        shape: PadShape::Circle {
                            diameter_nm: d.land_w,
                        },
                        at: [x, y],
                        rot_mdeg: 0,
                        side: Side::Top,
                        hole: Some(Hole {
                            shape: HoleShape::Round {
                                diameter_nm: d.hole_d,
                            },
                            plated: true,
                            offset: None,
                        }),
                        mask: Opening::Default,
                        paste: Opening::None,
                        number: None,
                        kind: None,
                    });
                }
            }
            out
        }
        Style::Hybrid24 => {
            let mut out = Vec::with_capacity(24);
            for (row, y) in [(USB24_ROW_A, d.land_y), (USB24_ROW_B, d.row_b_y)] {
                for (k, (key, _)) in row.iter().enumerate() {
                    let k = i64::try_from(k).unwrap_or(0);
                    let x = (2 * k - 11) * d.pitch / 2;
                    out.push(smd(key, [x, y], [d.land_w, d.land_l]));
                }
            }
            out
        }
    }
}

fn all_pads(d: &Dims) -> Vec<Pad> {
    let mut pads = signal_pads(d);
    let shield_specs = [
        (
            "S1",
            [-d.shield_x, d.front_shield_y],
            [d.front_shield_w, d.front_shield_l],
            [d.front_slot_w, d.front_slot_l],
        ),
        (
            "S2",
            [d.shield_x, d.front_shield_y],
            [d.front_shield_w, d.front_shield_l],
            [d.front_slot_w, d.front_slot_l],
        ),
        (
            "S3",
            [-d.shield_x, d.rear_shield_y],
            [d.rear_shield_w, d.rear_shield_l],
            [d.rear_slot_w, d.rear_slot_l],
        ),
        (
            "S4",
            [d.shield_x, d.rear_shield_y],
            [d.rear_shield_w, d.rear_shield_l],
            [d.rear_slot_w, d.rear_slot_l],
        ),
    ];
    for (key, at, size, slot) in shield_specs {
        if d.style == Style::Smd16 {
            pads.push(Pad {
                key: key.into(),
                terminal: key.into(),
                shape: PadShape::Rect { size },
                at,
                rot_mdeg: 0,
                side: Side::Top,
                hole: None,
                mask: Opening::Default,
                paste: Opening::Default,
                number: Some("SHIELD".into()),
                kind: None,
            });
        } else {
            pads.push(Pad {
                key: key.into(),
                terminal: key.into(),
                shape: PadShape::Oval { size },
                at,
                rot_mdeg: 0,
                side: Side::Top,
                hole: Some(Hole {
                    shape: HoleShape::Slot {
                        size: slot,
                        rot_mdeg: None,
                    },
                    plated: true,
                    offset: None,
                }),
                mask: Opening::Default,
                paste: Opening::Default,
                number: Some("SHIELD".into()),
                kind: None,
            });
        }
    }
    // Optional NPTH locating holes.
    if d.peg_hole > 0 && d.peg_x > 0 && d.style != Style::Tht16 {
        for (key, sign) in [("NPTH1", -1), ("NPTH2", 1)] {
            pads.push(Pad {
                key: key.into(),
                terminal: String::new(),
                shape: PadShape::Circle {
                    diameter_nm: d.peg_hole,
                },
                at: [sign * d.peg_x, d.peg_y],
                rot_mdeg: 0,
                side: Side::Top,
                hole: Some(Hole {
                    shape: HoleShape::Round {
                        diameter_nm: d.peg_hole,
                    },
                    plated: false,
                    offset: None,
                }),
                mask: Opening::Expansion(0),
                paste: Opening::None,
                number: Some(String::new()),
                kind: None,
            });
        }
    }
    pads
}

fn symbol(style: Style) -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let (left_pins, right_pins): (Vec<&str>, Vec<&str>) = match style {
        Style::Hybrid16 | Style::Smd16 => (
            vec!["A1B12", "A4B9", "A5", "A6", "A7", "A8"],
            vec!["B1A12", "B4A9", "B5", "B6", "B7", "B8"],
        ),
        Style::Tht16 => (
            USB16_ROW_A.iter().map(|(k, _)| *k).collect(),
            USB16_ROW_B.iter().map(|(k, _)| *k).collect(),
        ),
        Style::Hybrid24 => (
            USB24_ROW_A.iter().map(|(k, _)| *k).collect(),
            USB24_ROW_B.iter().map(|(k, _)| *k).collect(),
        ),
    };
    let rows = i64::try_from(left_pins.len().max(right_pins.len())).unwrap_or(6);
    let bottom = -rows * m;
    sym.shape(
        Primitive::Rect {
            min: [-4 * m, bottom],
            max: [4 * m, m],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    sym.labels(m, bottom - m);
    for (idx, key) in left_pins.iter().enumerate() {
        let i = i64::try_from(idx).unwrap_or(0);
        sym.pins.push(SymbolPin {
            terminal: (*key).into(),
            at: [-6 * m, -i * m],
            length_nm: 2 * m,
            rot_mdeg: RIGHT,
            show_name: true,
            show_number: true,
        });
    }
    for (idx, key) in right_pins.iter().enumerate() {
        let i = i64::try_from(idx).unwrap_or(0);
        sym.pins.push(SymbolPin {
            terminal: (*key).into(),
            at: [6 * m, -i * m],
            length_nm: 2 * m,
            rot_mdeg: LEFT,
            show_name: true,
            show_number: true,
        });
    }
    sym.pins.push(SymbolPin {
        terminal: "SHIELD".into(),
        at: [0, bottom - m],
        length_nm: m,
        rot_mdeg: UP,
        show_name: true,
        show_number: false,
    });
    Symbol {
        units: vec![sym.unit("A")],
    }
}

mod parts {
    include!(concat!(env!("OUT_DIR"), "/parts.rs"));
}

fn model(d: &Dims) -> v1::Model {
    let mut values = v1::Params::new();
    let mut set = |k: &str, v: i64| {
        values.insert(k.into(), ParamValue::Int(v));
    };
    set("width", d.width);
    set("depth", d.depth);
    set("height", d.height);
    set("opening_w", OPENING_W_NM);
    set("opening_h", OPENING_H_NM);
    set("opening_z", d.opening_z);
    set("shell_t", SHELL_T_NM);
    set("pitch", d.pitch);

    let asset = match d.style {
        Style::Hybrid16 => {
            set("vbus_x", d.vbus_x());
            set("gnd_x", d.gnd_x());
            set("signal_tail_w", (d.land_w * 2 / 3).max(160 * UM));
            set("power_tail_w", (d.power_land_w * 3 / 4).max(300 * UM));
            set("land_y", d.land_y);
            set("tail_start", d.tail_start());
            set("tail_end", d.tail_end());
            set("stake_x", d.shield_x);
            set("front_y", d.front_shield_y);
            set("rear_y", d.rear_shield_y);
            set("front_stake_len", (d.front_slot_l - 300 * UM).max(600 * UM));
            set("rear_stake_len", (d.rear_slot_l - 300 * UM).max(600 * UM));
            set("stake_length", d.stake_length);
            set("peg_x", d.peg_x);
            set("peg_y", d.peg_y);
            set("peg_d", (d.peg_hole - 150 * UM).max(300 * UM));
            parts::USBC_16P_HYBRID
        }
        Style::Smd16 => {
            set("vbus_x", d.vbus_x());
            set("gnd_x", d.gnd_x());
            set("signal_tail_w", (d.land_w * 2 / 3).max(160 * UM));
            set("power_tail_w", (d.power_land_w * 3 / 4).max(300 * UM));
            set("land_y", d.land_y);
            set("tail_start", d.tail_start());
            set("tail_end", d.tail_end());
            set("foot_outer_x", d.foot_outer_x);
            set("front_y", d.front_shield_y);
            set("rear_y", d.rear_shield_y);
            set("foot_len", (d.front_shield_l * 7 / 10).max(800 * UM));
            set("peg_x", d.peg_x);
            set("peg_y", d.peg_y);
            set("peg_d", (d.peg_hole - 150 * UM).max(300 * UM));
            parts::USBC_16P_SMD
        }
        Style::Tht16 => {
            set("row_b_y", d.row_b_y);
            set("row_a_y", d.land_y);
            set("stake_x", d.shield_x);
            set("front_y", d.front_shield_y);
            set("rear_y", d.rear_shield_y);
            set("front_stake_len", (d.front_slot_l - 300 * UM).max(600 * UM));
            set("rear_stake_len", (d.rear_slot_l - 350 * UM).max(700 * UM));
            set("stake_length", d.stake_length);
            parts::USBC_16P_THT
        }
        Style::Hybrid24 => {
            set("row_b_y", d.row_b_y);
            set("row_a_y", d.land_y);
            set("tail_w", (d.land_w * 2 / 3).max(160 * UM));
            set("row_b_len", (d.land_l * 75 / 100).max(600 * UM));
            set("row_a_start", d.row_a_start());
            set("row_a_end", d.row_a_end());
            set("stake_x", d.shield_x);
            set("front_y", d.front_shield_y);
            set("rear_y", d.rear_shield_y);
            set("front_stake_len", (d.front_slot_l - 300 * UM).max(600 * UM));
            set("rear_stake_len", (d.rear_slot_l - 300 * UM).max(600 * UM));
            set("stake_length", d.stake_length);
            set("peg_x", d.peg_x);
            set("peg_y", d.peg_y);
            set("peg_d", (d.peg_hole - 150 * UM).max(300 * UM));
            parts::USBC_24P_HYBRID
        }
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// First-class external panel I/O mating port at the front stadium aperture.
///
/// Matches the `.solidcraft` `opening` datum: origin `[0, -depth/2, opening_z]`,
/// outward mating axis `-Y`, index axis `+X` (left-to-right across the tongue).
fn opening_port(d: &Dims) -> MatingPort {
    let front_y = -half(d.depth);
    let engagement_nm = 6_500_000.min((d.depth - 500 * UM).max(1_000_000));
    let contact_y = front_y + half(engagement_nm);
    let tongue_half_t = 350 * UM;
    let mut contacts: Vec<PortContact> = Vec::new();
    match d.style {
        Style::Hybrid16 | Style::Smd16 => {
            let xs = [
                -d.gnd_x(),
                -d.vbus_x(),
                -(7 * d.pitch) / 2,
                -(5 * d.pitch) / 2,
                -(3 * d.pitch) / 2,
                -d.pitch / 2,
                d.pitch / 2,
                (3 * d.pitch) / 2,
                (5 * d.pitch) / 2,
                (7 * d.pitch) / 2,
                d.vbus_x(),
                d.gnd_x(),
            ];
            for (idx, ((key, _, _), x)) in USB16_SINGLE_PINS.iter().zip(xs).enumerate() {
                let index = u32::try_from(idx + 1).unwrap_or(u32::MAX);
                contacts.push(ports::contact(index, *key, [x, contact_y, d.opening_z]));
            }
        }
        Style::Tht16 => {
            for (row_idx, (row, z_off)) in [
                (USB16_ROW_A.as_slice(), tongue_half_t),
                (USB16_ROW_B.as_slice(), -tongue_half_t),
            ]
            .into_iter()
            .enumerate()
            {
                for (k, (key, _)) in row.iter().enumerate() {
                    let ki = i64::try_from(k).unwrap_or(0);
                    let x = (2 * ki - 7) * d.pitch / 2;
                    let index = u32::try_from(row_idx * 8 + k + 1).unwrap_or(u32::MAX);
                    contacts.push(ports::contact(
                        index,
                        *key,
                        [x, contact_y, d.opening_z + z_off],
                    ));
                }
            }
        }
        Style::Hybrid24 => {
            for (row_idx, (row, z_off)) in [
                (USB24_ROW_A.as_slice(), tongue_half_t),
                (USB24_ROW_B.as_slice(), -tongue_half_t),
            ]
            .into_iter()
            .enumerate()
            {
                for (k, (key, _)) in row.iter().enumerate() {
                    let ki = i64::try_from(k).unwrap_or(0);
                    let x = (2 * ki - 11) * d.pitch / 2;
                    let index = u32::try_from(row_idx * 12 + k + 1).unwrap_or(u32::MAX);
                    contacts.push(ports::contact(
                        index,
                        *key,
                        [x, contact_y, d.opening_z + z_off],
                    ));
                }
            }
        }
    }
    ports::panel_io(PanelIoSpec {
        name: "opening".into(),
        frame: ports::frame([0, front_y, d.opening_z], ports::NEG_Y, ports::POS_X),
        standard: "usb-c".into(),
        gender: PortGender::Female,
        keying: Keying::Symmetric180,
        engagement_nm,
        keepout: Some(ports::keepout(
            [OPENING_W_NM, OPENING_H_NM],
            OPENING_H_NM / 2,
            12 * MM,
        )),
        contacts,
    })
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = all_pads(&d);
    let body = Box2::centred([0, 0], [d.width, d.depth]);
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    // Pin-1 silkscreen dot behind the A1 / A1B12 pad.
    if let Some(first) = pads.first() {
        let half_l = land::pad_box(first).size()[1] / 2;
        silk.push(Graphic {
            key: "pin1".into(),
            shape: Primitive::Circle {
                center: [
                    first.at[0],
                    first.at[1]
                        + half_l
                        + mask_expansion.max(0)
                        + land::SILK_PAD_CLEARANCE_NM
                        + 2 * PIN_ONE_DOT_RADIUS_NM,
                ],
                radius_nm: PIN_ONE_DOT_RADIUS_NM,
            },
            stroke_nm: 0,
            fill: Fill::Solid,
        });
    }

    let term_pads: Vec<&Pad> = pads.iter().filter(|p| !p.terminal.is_empty()).collect();
    let keys: Vec<String> = term_pads.iter().map(|p| p.terminal.clone()).collect();
    let leads: Vec<Lead> = term_pads
        .iter()
        .map(|p| Lead {
            key: p.terminal.clone(),
            contact: [p.at[0], p.at[1], 0],
        })
        .collect();
    let pin1 = match d.style {
        Style::Hybrid16 | Style::Smd16 => "A1B12",
        Style::Tht16 | Style::Hybrid24 => "A1",
    };

    let component_part = request.scope == Scope::Component;
    let mut terminals: Vec<Terminal> = Vec::new();
    let mut push_term = |key: &str, name: &str| {
        terminals.push(Terminal {
            key: key.into(),
            name: name.into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        });
    };
    match d.style {
        Style::Hybrid16 | Style::Smd16 => {
            for (k, n, _) in USB16_SINGLE_PINS {
                push_term(k, n);
            }
        }
        Style::Tht16 => {
            for (k, n) in USB16_ROW_A.iter().chain(&USB16_ROW_B) {
                push_term(k, n);
            }
        }
        Style::Hybrid24 => {
            for (k, n) in USB24_ROW_A.iter().chain(&USB24_ROW_B) {
                push_term(k, n);
            }
        }
    }
    push_term("SHIELD", "SHIELD");

    let mating_ports = vec![opening_port(&d)];
    ports::validate_ports(&mating_ports, &terminals)?;
    let package = Package {
        ports: mating_ports,
        terminals: keys.clone(),
        geometry: PackageGeometry {
            envelope_nm: d.envelope(),
            max_envelope_nm: None,
            seating_nm: 0,
            leads,
            pin1: pin1.into(),
        },
    };
    let footprint = Footprint {
        bridges: Vec::new(),
        pads,
        courtyard,
        silk,
        assembly: land::assembly(body),
        keepouts: Vec::new(),
    };

    let binding = if component_part {
        keys.iter()
            .map(|k| BindingEntry {
                package_terminal: k.clone(),
                terminal: if SHIELD_KEYS.contains(&k.as_str()) {
                    "SHIELD".into()
                } else {
                    k.clone()
                },
            })
            .collect()
    } else {
        Vec::new()
    };

    let name = match d.style {
        Style::Hybrid16 => "USB Type-C receptacle, 16-pin SMD/THT hybrid",
        Style::Smd16 => "USB Type-C receptacle, 16-pin SMD",
        Style::Tht16 => "USB Type-C receptacle, 16-pin DIP/THT",
        Style::Hybrid24 => "USB Type-C receptacle, 24-pin full-feature",
    };

    Ok(Generation {
        orderable: Vec::new(),
        marking: None,
        component: component_part.then(|| Component {
            ties: Default::default(),
            assembly: Default::default(),
            terminals,
            prefix: "J".into(),
            name: name.into(),
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(d.style)),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "USB Type-C receptacle with drawn stainless-steel stadium shell, rolled front entry lip, recessed LCP inner tongue with visible gold contact array, rear LCP insulator, and stamped shield mounting legs."
                .into(),
        ],
    })
}

impl Generator for UsbCReceptacle {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
