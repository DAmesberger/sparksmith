//! The barrel-jack generator: right-angle DC power barrel jacks (through-hole
//! 3-pin with shunt switch, shielded through-hole 2-pin, and surface-mount
//! 3-pin) as a symbol, package, footprint and 3D model.
//!
//! Frame: x = 0 is the barrel centerline, y = 0 is the housing center (plug
//! enters from −y), z = 0 is the seating plane.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::ports::{self, PanelIoSpec};
use sparksmith_generator_sdk::units::{MM, UM, div_round};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Choice, Component, Description, Direction, Effect, Fill,
    Footprint, Generation, Grammar, Hole, HoleShape, Keying, Lead, MatingPort, Opening, Package,
    PackageGeometry, Pad, PadShape, Param, ParamType, ParamValue, PartOffer, PortGender, Preset,
    Primitive, Problem, Request, Rule, Scope, Side, Symbol, SymbolPin, Terminal,
};
use sparksmith_generator_sdk::{Generator, export_generator};

const PRESETS: &str = include_str!("../presets.json");
const VERSION: u32 = 2;
const PIN_ONE_DOT_RADIUS_NM: i64 = 250_000;
const SMD_FOOT_INSET_NM: i64 = 200_000;

pub struct BarrelJack;

export_generator!(BarrelJack);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Tht3Pin,
    ThtShielded,
    Smd3Pin,
}

impl Style {
    const ALL: [(Self, &'static str, &'static str); 3] = [
        (Self::Tht3Pin, "tht_3pin", "Through-hole 3-pin (with shunt)"),
        (
            Self::ThtShielded,
            "tht_shielded",
            "Through-hole 2-pin, shielded",
        ),
        (
            Self::Smd3Pin,
            "smd_3pin",
            "Surface-mount 3-pin (with shunt)",
        ),
    ];

    fn of(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map(|(s, _, _)| *s)
    }
}

fn len(key: &str, label: &str, min_nm: i64, max_nm: i64, default: i64, group: &str) -> Param {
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
    len(key, label, -25 * MM, 25 * MM, default, group)
}

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "bezel_depth",
    "bore_diameter",
    "bore_z",
    "bore_depth",
    "tail_length",
    "p1_x",
    "p1_y",
    "p1_pad_w",
    "p1_pad_l",
    "p1_slot_w",
    "p1_slot_l",
    "p2_x",
    "p2_y",
    "p2_pad_w",
    "p2_pad_l",
    "p2_slot_w",
    "p2_slot_l",
    "p3_x",
    "p3_y",
    "p3_pad_w",
    "p3_pad_l",
    "p3_slot_w",
    "p3_slot_l",
    "shield_x",
    "shield_y",
    "shield_pad_w",
    "shield_pad_l",
    "shield_slot_w",
    "shield_slot_l",
    "peg_y1",
    "peg_y2",
    "peg_hole",
];

fn description_with(presets: Vec<Preset>) -> Description {
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "style".into(),
            label: "Mounting style".into(),
            help: None,
            ty: ParamType::Enum {
                choices: Style::ALL
                    .iter()
                    .map(|(_, key, label)| Choice {
                        key: (*key).into(),
                        label: (*label).into(),
                    })
                    .collect(),
            },
            default: ParamValue::Text("tht_3pin".into()),
            group: Some("body".into()),
            context: None,
            ..Param::BLANK
        },
        len(
            "body_width",
            "Housing width",
            5 * MM,
            20 * MM,
            9 * MM,
            "body",
        ),
        len(
            "body_depth",
            "Housing depth",
            8 * MM,
            25 * MM,
            14_400_000,
            "body",
        ),
        len(
            "body_height",
            "Housing height",
            5 * MM,
            20 * MM,
            11 * MM,
            "body",
        ),
        len(
            "bezel_depth",
            "Front bezel step depth",
            MM,
            8 * MM,
            3_500_000,
            "body",
        )
        .visible_unless("style", &["tht_shielded"]),
        len(
            "bore_diameter",
            "Front entry bore diameter",
            3 * MM,
            12 * MM,
            6_500_000,
            "body",
        ),
        len(
            "bore_z",
            "Barrel axis height above board",
            2 * MM,
            15 * MM,
            6_500_000,
            "body",
        ),
        len(
            "bore_depth",
            "Plug insertion bore depth",
            4 * MM,
            18 * MM,
            9_500_000,
            "body",
        ),
        len(
            "pin_diameter",
            "Center pin diameter",
            800 * UM,
            4 * MM,
            2 * MM,
            "body",
        )
        .quick_lengths_nm(&[2_000_000, 2_100_000, 2_500_000]),
        len(
            "tail_length",
            "Through-hole blade length below board",
            MM,
            8 * MM,
            3_500_000,
            "leads",
        )
        .visible_unless("style", &["smd_3pin"]),
        coord("p1_x", "Pin 1 (VIN) center x", 0, "lands"),
        coord("p1_y", "Pin 1 (VIN) center y", 6_500_000, "lands"),
        len(
            "p1_pad_w",
            "Pin 1 pad width (x)",
            800 * UM,
            8 * MM,
            2_600_000,
            "lands",
        ),
        len(
            "p1_pad_l",
            "Pin 1 pad length (y)",
            800 * UM,
            8 * MM,
            2_000_000,
            "lands",
        ),
        len(
            "p1_slot_w",
            "Pin 1 slot width (x)",
            400 * UM,
            6 * MM,
            1_600_000,
            "lands",
        )
        .visible_unless("style", &["smd_3pin"]),
        len(
            "p1_slot_l",
            "Pin 1 slot length (y)",
            400 * UM,
            6 * MM,
            1_000_000,
            "lands",
        )
        .visible_unless("style", &["smd_3pin"]),
        coord("p2_x", "Pin 2 (GND) center x", 0, "lands"),
        coord("p2_y", "Pin 2 (GND) center y", 500_000, "lands"),
        len(
            "p2_pad_w",
            "Pin 2 pad width (x)",
            800 * UM,
            8 * MM,
            2_600_000,
            "lands",
        ),
        len(
            "p2_pad_l",
            "Pin 2 pad length (y)",
            800 * UM,
            8 * MM,
            2_000_000,
            "lands",
        ),
        len(
            "p2_slot_w",
            "Pin 2 slot width (x)",
            400 * UM,
            6 * MM,
            1_600_000,
            "lands",
        )
        .visible_unless("style", &["smd_3pin"]),
        len(
            "p2_slot_l",
            "Pin 2 slot length (y)",
            400 * UM,
            6 * MM,
            1_000_000,
            "lands",
        )
        .visible_unless("style", &["smd_3pin"]),
        coord("p3_x", "Pin 3 (SHUNT) center x", 4_700_000, "lands")
            .visible_unless("style", &["tht_shielded"]),
        coord("p3_y", "Pin 3 (SHUNT) center y", 3_500_000, "lands")
            .visible_unless("style", &["tht_shielded"]),
        len(
            "p3_pad_w",
            "Pin 3 pad width (x)",
            800 * UM,
            8 * MM,
            2_000_000,
            "lands",
        )
        .visible_unless("style", &["tht_shielded"]),
        len(
            "p3_pad_l",
            "Pin 3 pad length (y)",
            800 * UM,
            8 * MM,
            4_000_000,
            "lands",
        )
        .visible_unless("style", &["tht_shielded"]),
        len(
            "p3_slot_w",
            "Pin 3 slot width (x)",
            400 * UM,
            6 * MM,
            1_000_000,
            "lands",
        )
        .visible_when_is("style", &["tht_3pin"]),
        len(
            "p3_slot_l",
            "Pin 3 slot length (y)",
            400 * UM,
            6 * MM,
            3_000_000,
            "lands",
        )
        .visible_when_is("style", &["tht_3pin"]),
        len(
            "shield_x",
            "Shield tab half-span x",
            2 * MM,
            12 * MM,
            4_500_000,
            "shield",
        )
        .visible_when_is("style", &["tht_shielded"]),
        coord("shield_y", "Shield tab center y", -1_500_000, "shield")
            .visible_when_is("style", &["tht_shielded"]),
        len(
            "shield_pad_w",
            "Shield pad width (x)",
            800 * UM,
            8 * MM,
            2_000_000,
            "shield",
        )
        .visible_when_is("style", &["tht_shielded"]),
        len(
            "shield_pad_l",
            "Shield pad length (y)",
            800 * UM,
            8 * MM,
            3_500_000,
            "shield",
        )
        .visible_when_is("style", &["tht_shielded"]),
        len(
            "shield_slot_w",
            "Shield slot width (x)",
            400 * UM,
            6 * MM,
            1_000_000,
            "shield",
        )
        .visible_when_is("style", &["tht_shielded"]),
        len(
            "shield_slot_l",
            "Shield slot length (y)",
            400 * UM,
            6 * MM,
            2_500_000,
            "shield",
        )
        .visible_when_is("style", &["tht_shielded"]),
        coord("peg_y1", "Front locating peg y", -3_500_000, "mechanical")
            .visible_unless("style", &["tht_3pin"]),
        coord("peg_y2", "Rear locating peg y", 4_800_000, "mechanical")
            .visible_when_is("style", &["smd_3pin"]),
        len(
            "peg_hole",
            "Locating peg hole diameter",
            600 * UM,
            4 * MM,
            1_600_000,
            "mechanical",
        )
        .visible_unless("style", &["tht_3pin"]),
    ];
    let rules = vec![
        Rule {
            text: "Entry bore fits inside the housing height and width; center pin fits inside the bore".into(),
            fields: vec![
                "bore_diameter".into(),
                "bore_z".into(),
                "body_width".into(),
                "body_height".into(),
                "pin_diameter".into(),
            ],
        },
        Rule {
            text: "Plated slots stay inside their copper pads".into(),
            fields: vec![
                "p1_slot_w".into(),
                "p1_pad_w".into(),
                "p2_slot_w".into(),
                "p2_pad_w".into(),
            ],
        },
    ];
    let offer = PartOffer {
        families: vec!["power_connector".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "dc barrel jack".into(),
                "dc power jack".into(),
                "barrel jack".into(),
            ],
            examples: vec!["dc barrel jack 2.1mm".into()],
        }],
        instance_fields: Vec::new(),
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "barrel-jack".into(),
            version: VERSION,
            title: "DC power barrel jacks".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make a DC power barrel jack".into()),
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

struct PinSpec {
    x: i64,
    y: i64,
    pad_w: i64,
    pad_l: i64,
    slot_w: i64,
    slot_l: i64,
}

struct Dims {
    style: Style,
    body_w: i64,
    body_d: i64,
    body_h: i64,
    bezel_d: i64,
    bore_d: i64,
    bore_z: i64,
    bore_depth: i64,
    pin_d: i64,
    tail_len: i64,
    p1: PinSpec,
    p2: PinSpec,
    p3: PinSpec,
    shield_x: i64,
    shield_y: i64,
    shield_pad: [i64; 2],
    shield_slot: [i64; 2],
    peg_y1: i64,
    peg_y2: i64,
    peg_hole: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

impl Dims {
    fn blade_dims(slot_w: i64, slot_l: i64) -> [i64; 2] {
        // Long axis of blade sits cleanly inside slot (slot - 0.4 mm, min 0.45 mm);
        // blade thickness is 0.45 mm across the short axis.
        if slot_w >= slot_l {
            [(slot_w - 400_000).max(450_000), 450_000]
        } else {
            [450_000, (slot_l - 400_000).max(450_000)]
        }
    }

    fn smd_foot(pad_w: i64, pad_l: i64) -> [i64; 2] {
        [
            (pad_w - 2 * SMD_FOOT_INSET_NM).max(600_000),
            (pad_l - 2 * SMD_FOOT_INSET_NM).max(600_000),
        ]
    }

    fn pin_body_dims(&self, pin: &PinSpec) -> [i64; 2] {
        match self.style {
            Style::Smd3Pin => Self::smd_foot(pin.pad_w, pin.pad_l),
            Style::Tht3Pin | Style::ThtShielded => Self::blade_dims(pin.slot_w, pin.slot_l),
        }
    }

    fn shield_blade_dims(&self) -> [i64; 2] {
        [550_000, (self.shield_slot[1] - 500_000).max(600_000)]
    }

    fn peg_diameter(&self) -> i64 {
        (self.peg_hole - 200_000).max(400_000)
    }

    fn envelope(&self) -> [i64; 3] {
        let mut rx = half(self.body_w);
        let mut ry = half(self.body_d);
        let mut cover = |cx: i64, cy: i64, wx: i64, wy: i64| {
            rx = rx.max(cx.abs() + half(wx));
            ry = ry.max(cy.abs() + half(wy));
        };
        let b1 = self.pin_body_dims(&self.p1);
        let b2 = self.pin_body_dims(&self.p2);
        cover(self.p1.x, self.p1.y, b1[0], b1[1]);
        cover(self.p2.x, self.p2.y, b2[0], b2[1]);
        match self.style {
            Style::Tht3Pin | Style::Smd3Pin => {
                let b3 = self.pin_body_dims(&self.p3);
                cover(self.p3.x, self.p3.y, b3[0], b3[1]);
            }
            Style::ThtShielded => {
                let sh = self.shield_blade_dims();
                cover(self.shield_x, self.shield_y, sh[0], sh[1]);
                let pd = self.peg_diameter();
                cover(0, self.peg_y1, pd, pd);
            }
        }
        if self.style == Style::Smd3Pin {
            let pd = self.peg_diameter();
            cover(0, self.peg_y1, pd, pd);
            cover(0, self.peg_y2, pd, pd);
        }
        [2 * rx, 2 * ry, self.body_h]
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let style_str = args.text("style").map_err(one)?;
    let style = Style::of(style_str).ok_or_else(|| {
        vec![problem(
            "param.out_of_range",
            "style",
            format!("Unknown mounting style '{style_str}'."),
        )]
    })?;
    let pin = |prefix: &str| -> Result<PinSpec, Vec<Problem>> {
        Ok(PinSpec {
            x: int(&format!("{prefix}_x"))?,
            y: int(&format!("{prefix}_y"))?,
            pad_w: int(&format!("{prefix}_pad_w"))?,
            pad_l: int(&format!("{prefix}_pad_l"))?,
            slot_w: int(&format!("{prefix}_slot_w"))?,
            slot_l: int(&format!("{prefix}_slot_l"))?,
        })
    };
    let d = Dims {
        style,
        body_w: int("body_width")?,
        body_d: int("body_depth")?,
        body_h: int("body_height")?,
        bezel_d: int("bezel_depth")?,
        bore_d: int("bore_diameter")?,
        bore_z: int("bore_z")?,
        bore_depth: int("bore_depth")?,
        pin_d: int("pin_diameter")?,
        tail_len: int("tail_length")?,
        p1: pin("p1")?,
        p2: pin("p2")?,
        p3: pin("p3")?,
        shield_x: int("shield_x")?,
        shield_y: int("shield_y")?,
        shield_pad: [int("shield_pad_w")?, int("shield_pad_l")?],
        shield_slot: [int("shield_slot_w")?, int("shield_slot_l")?],
        peg_y1: int("peg_y1")?,
        peg_y2: int("peg_y2")?,
        peg_hole: int("peg_hole")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, msg: &str| {
        problems.push(problem("param.inconsistent", field, msg.to_string()));
    };
    if d.bore_d + 1_000_000 > d.body_w
        || d.bore_z - half(d.bore_d) <= 400_000
        || d.bore_z + half(d.bore_d) >= d.body_h - 400_000
    {
        refuse(
            "bore_diameter",
            "Entry bore does not fit cleanly inside the housing.",
        );
    }
    if d.pin_d >= d.bore_d - 1_500_000 {
        refuse(
            "pin_diameter",
            "Center pin must be smaller than the entry bore.",
        );
    }
    if d.bore_depth >= d.body_d - 1_500_000 {
        refuse(
            "bore_depth",
            "Plug bore depth must stay shorter than the housing depth.",
        );
    }
    if d.style != Style::Smd3Pin {
        if d.p1.slot_w >= d.p1.pad_w || d.p1.slot_l >= d.p1.pad_l {
            refuse("p1_slot_w", "Pin 1 slot must stay inside its copper pad.");
        }
        if d.p2.slot_w >= d.p2.pad_w || d.p2.slot_l >= d.p2.pad_l {
            refuse("p2_slot_w", "Pin 2 slot must stay inside its copper pad.");
        }
        if d.style == Style::Tht3Pin && (d.p3.slot_w >= d.p3.pad_w || d.p3.slot_l >= d.p3.pad_l) {
            refuse("p3_slot_w", "Pin 3 slot must stay inside its copper pad.");
        }
        if d.style == Style::ThtShielded
            && (d.shield_slot[0] >= d.shield_pad[0] || d.shield_slot[1] >= d.shield_pad[1])
        {
            refuse(
                "shield_slot_w",
                "Shield slot must stay inside its copper pad.",
            );
        }
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn slot_pad(key: &str, at: [i64; 2], pad_size: [i64; 2], slot_size: [i64; 2]) -> Pad {
    Pad {
        key: key.into(),
        terminal: key.into(),
        shape: PadShape::Oval { size: pad_size },
        at,
        rot_mdeg: 0,
        side: Side::Top,
        hole: Some(Hole {
            shape: HoleShape::Slot {
                size: slot_size,
                rot_mdeg: None,
            },
            plated: true,
            offset: None,
        }),
        mask: Opening::Default,
        paste: Opening::None,
        number: None,
        kind: None,
    }
}

fn smd_pad(key: &str, at: [i64; 2], size: [i64; 2]) -> Pad {
    Pad {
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
    }
}

fn npth(key: &str, at: [i64; 2], diameter_nm: i64) -> Pad {
    Pad {
        key: key.into(),
        terminal: String::new(),
        shape: PadShape::Circle { diameter_nm },
        at,
        rot_mdeg: 0,
        side: Side::Top,
        hole: Some(Hole {
            shape: HoleShape::Round { diameter_nm },
            plated: false,
            offset: None,
        }),
        mask: Opening::Default,
        paste: Opening::None,
        number: Some(String::new()),
        kind: None,
    }
}

fn pads(d: &Dims) -> Vec<Pad> {
    match d.style {
        Style::Tht3Pin => vec![
            slot_pad(
                "1",
                [d.p1.x, d.p1.y],
                [d.p1.pad_w, d.p1.pad_l],
                [d.p1.slot_w, d.p1.slot_l],
            ),
            slot_pad(
                "2",
                [d.p2.x, d.p2.y],
                [d.p2.pad_w, d.p2.pad_l],
                [d.p2.slot_w, d.p2.slot_l],
            ),
            slot_pad(
                "3",
                [d.p3.x, d.p3.y],
                [d.p3.pad_w, d.p3.pad_l],
                [d.p3.slot_w, d.p3.slot_l],
            ),
        ],
        Style::ThtShielded => vec![
            slot_pad(
                "1",
                [d.p1.x, d.p1.y],
                [d.p1.pad_w, d.p1.pad_l],
                [d.p1.slot_w, d.p1.slot_l],
            ),
            slot_pad(
                "2",
                [d.p2.x, d.p2.y],
                [d.p2.pad_w, d.p2.pad_l],
                [d.p2.slot_w, d.p2.slot_l],
            ),
            slot_pad(
                "SH1",
                [-d.shield_x, d.shield_y],
                d.shield_pad,
                d.shield_slot,
            ),
            slot_pad("SH2", [d.shield_x, d.shield_y], d.shield_pad, d.shield_slot),
            npth("H1", [0, d.peg_y1], d.peg_hole),
        ],
        Style::Smd3Pin => vec![
            smd_pad("1", [d.p1.x, d.p1.y], [d.p1.pad_w, d.p1.pad_l]),
            smd_pad("2", [d.p2.x, d.p2.y], [d.p2.pad_w, d.p2.pad_l]),
            smd_pad("3", [d.p3.x, d.p3.y], [d.p3.pad_w, d.p3.pad_l]),
            npth("H1", [0, d.peg_y1], d.peg_hole),
            npth("H2", [0, d.peg_y2], d.peg_hole),
        ],
    }
}

fn symbol(style: Style) -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let bottom = -4 * m;
    sym.shape(
        Primitive::Rect {
            min: [-3 * m, bottom],
            max: [3 * m, m],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    sym.labels(m, bottom);
    sym.pins.push(SymbolPin {
        terminal: "1".into(),
        at: [5 * m, 0],
        length_nm: 2 * m,
        rot_mdeg: LEFT,
        show_name: true,
        show_number: true,
    });
    sym.pins.push(SymbolPin {
        terminal: "2".into(),
        at: [5 * m, -3 * m],
        length_nm: 2 * m,
        rot_mdeg: LEFT,
        show_name: true,
        show_number: true,
    });
    if style != Style::ThtShielded {
        sym.pins.push(SymbolPin {
            terminal: "3".into(),
            at: [5 * m, -2 * m],
            length_nm: 2 * m,
            rot_mdeg: LEFT,
            show_name: true,
            show_number: true,
        });
    } else {
        sym.pins.push(SymbolPin {
            terminal: "SHIELD".into(),
            at: [-5 * m, -2 * m],
            length_nm: 2 * m,
            rot_mdeg: RIGHT,
            show_name: true,
            show_number: false,
        });
    }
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
    set("body_w", d.body_w);
    set("body_d", d.body_d);
    set("body_h", d.body_h);
    set("bore_d", d.bore_d);
    set("bore_z", d.bore_z);
    set("bore_depth", d.bore_depth);
    set("pin_d", d.pin_d);
    let b1 = d.pin_body_dims(&d.p1);
    let b2 = d.pin_body_dims(&d.p2);
    set("p1_x", d.p1.x);
    set("p1_y", d.p1.y);
    set("p1_wx", b1[0]);
    set("p1_wy", b1[1]);
    set("p2_x", d.p2.x);
    set("p2_y", d.p2.y);
    set("p2_wx", b2[0]);
    set("p2_wy", b2[1]);
    let asset = match d.style {
        Style::Tht3Pin => {
            let b3 = d.pin_body_dims(&d.p3);
            set("bezel_d", d.bezel_d);
            set("pin_recess", 1_400_000);
            set(
                "pin_end_y",
                (d.p2.y - half(b2[1]) - 600_000).min(-half(d.body_d) + d.bore_depth),
            );
            set("tail_len", d.tail_len);
            set("p3_x", d.p3.x);
            set("p3_y", d.p3.y);
            set("p3_wx", b3[0]);
            set("p3_wy", b3[1]);
            parts::BARREL_JACK_THT
        }
        Style::ThtShielded => {
            let sh = d.shield_blade_dims();
            set("shield_t", 350_000);
            set("pin_recess", 1_200_000);
            set("tail_len", d.tail_len);
            set("sh_x", d.shield_x);
            set("sh_y", d.shield_y);
            set("sh_wx", sh[0]);
            set("sh_wy", sh[1]);
            set("peg_y", d.peg_y1);
            set("peg_d", d.peg_diameter());
            set("peg_len", 1_800_000);
            parts::BARREL_JACK_THT_SHIELDED
        }
        Style::Smd3Pin => {
            let b3 = d.pin_body_dims(&d.p3);
            set("bezel_d", d.bezel_d);
            set("pin_recess", 1_400_000);
            set("foot_t", 350_000);
            set("p3_x", d.p3.x);
            set("p3_y", d.p3.y);
            set("p3_wx", b3[0]);
            set("p3_wy", b3[1]);
            set("peg_y1", d.peg_y1);
            set("peg_y2", d.peg_y2);
            set("peg_d", d.peg_diameter());
            set("peg_len", 1_400_000);
            parts::BARREL_JACK_SMD
        }
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// First-class external panel I/O mating port at the front barrel entry bore.
fn opening_port(d: &Dims) -> MatingPort {
    let front_y = -half(d.body_d);
    let contact_y = front_y + half(d.bore_depth);
    let standard = if d.pin_d >= 2_300_000 {
        "barrel-5.5x2.5"
    } else if d.pin_d >= 1_800_000 {
        "barrel-5.5x2.1"
    } else {
        "barrel-dc"
    };
    let contacts = vec![
        ports::contact(1, "1", [0, contact_y, d.bore_z]),
        ports::contact(2, "2", [0, contact_y, d.bore_z - half(d.bore_d)]),
    ];
    ports::panel_io(PanelIoSpec {
        name: "opening".into(),
        frame: ports::frame([0, front_y, d.bore_z], ports::NEG_Y, ports::POS_X),
        standard: standard.into(),
        gender: PortGender::Female,
        keying: Keying::FreeRotation,
        engagement_nm: d.bore_depth,
        keepout: Some(ports::keepout([d.bore_d, d.bore_d], d.bore_d / 2, 18 * MM)),
        contacts,
    })
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = pads(&d);
    let body = Box2 {
        min: [-half(d.body_w), -half(d.body_d)],
        max: [half(d.body_w), half(d.body_d)],
    };
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    silk.push(v1::Graphic {
        key: "pin1".into(),
        shape: Primitive::Circle {
            center: [
                d.p1.x,
                d.p1.y
                    + half(d.p1.pad_l)
                    + mask_expansion.max(0)
                    + land::SILK_PAD_CLEARANCE_NM
                    + 2 * PIN_ONE_DOT_RADIUS_NM,
            ],
            radius_nm: PIN_ONE_DOT_RADIUS_NM,
        },
        stroke_nm: 0,
        fill: Fill::Solid,
    });

    let mut pkg_terminals = vec!["1".to_string(), "2".to_string()];
    let mut leads = vec![
        Lead {
            key: "1".into(),
            contact: [d.p1.x, d.p1.y, 0],
        },
        Lead {
            key: "2".into(),
            contact: [d.p2.x, d.p2.y, 0],
        },
    ];
    match d.style {
        Style::Tht3Pin | Style::Smd3Pin => {
            pkg_terminals.push("3".into());
            leads.push(Lead {
                key: "3".into(),
                contact: [d.p3.x, d.p3.y, 0],
            });
        }
        Style::ThtShielded => {
            pkg_terminals.push("SH1".into());
            pkg_terminals.push("SH2".into());
            leads.push(Lead {
                key: "SH1".into(),
                contact: [-d.shield_x, d.shield_y, 0],
            });
            leads.push(Lead {
                key: "SH2".into(),
                contact: [d.shield_x, d.shield_y, 0],
            });
        }
    }

    let component_part = request.scope == Scope::Component;
    let mut comp_terminals = vec![
        Terminal {
            key: "1".into(),
            name: "VIN".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        },
        Terminal {
            key: "2".into(),
            name: "GND".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        },
    ];
    if d.style != Style::ThtShielded {
        comp_terminals.push(Terminal {
            key: "3".into(),
            name: "SHUNT".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        });
    } else {
        comp_terminals.push(Terminal {
            key: "SHIELD".into(),
            name: "SHIELD".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        });
    }
    let mating_ports = vec![opening_port(&d)];
    ports::validate_ports(&mating_ports, &comp_terminals)?;
    let package = Package {
        ports: mating_ports,
        terminals: pkg_terminals.clone(),
        geometry: PackageGeometry {
            envelope_nm: d.envelope(),
            max_envelope_nm: None,
            seating_nm: 0,
            leads,
            pin1: "1".into(),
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
        pkg_terminals
            .iter()
            .map(|k| BindingEntry {
                package_terminal: k.clone(),
                terminal: if k.starts_with("SH") {
                    "SHIELD".into()
                } else {
                    k.clone()
                },
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(Generation {
        orderable: Vec::new(),
        marking: None,
        component: component_part.then(|| Component {
            ties: Default::default(),
            assembly: Default::default(),
            terminals: comp_terminals,
            prefix: "J".into(),
            name: "DC power barrel jack".into(),
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(d.style)),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "Mating plug enters from −y; align front face with board edge or enclosure opening."
                .into(),
        ],
    })
}

impl Generator for BarrelJack {
    fn describe() -> Description {
        description()
    }
    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
