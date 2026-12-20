//! The rj45 generator: shielded, unshielded and LED-equipped MagJack 8P8C
//! modular Ethernet jacks as a symbol, package, footprint and photorealistic
//! 3D model.
//!
//! Frame: x = 0 is the modular jack centerline, y = 0 is the housing center
//! (plug enters from −y), z = 0 is the seating plane. Pins 1..8 run from −x
//! to +x at 1.27 mm horizontal pitch, staggered across `row_a_y` (odd pins
//! 1, 3, 5, 7) and `row_b_y` (even pins 2, 4, 6, 8).
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT, UP};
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
const SHIELD_POST_WX_NM: i64 = 350_000;
const SHIELD_POST_WY_NM: i64 = 1_200_000;
const PIN_WIDTH_NM: i64 = 460_000;

const LED_X: [i64; 4] = [-5_715_000, -3_175_000, 3_175_000, 5_715_000];
const LED_NAMES: [&str; 4] = ["LED_G+", "LED_G-", "LED_Y+", "LED_Y-"];

pub struct Rj45;

export_generator!(Rj45);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Variant {
    Shielded,
    MagjackLed,
    Unshielded,
}

impl Variant {
    const ALL: [(Self, &'static str, &'static str); 3] = [
        (Self::Shielded, "shielded", "Shielded 8P8C modular jack"),
        (
            Self::MagjackLed,
            "magjack_led",
            "Shielded MagJack with Green/Amber LEDs",
        ),
        (
            Self::Unshielded,
            "unshielded",
            "Unshielded 8P8C modular jack",
        ),
    ];

    fn of(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map(|(v, _, _)| *v)
    }

    fn shielded(self) -> bool {
        matches!(self, Self::Shielded | Self::MagjackLed)
    }

    fn has_leds(self) -> bool {
        matches!(self, Self::MagjackLed)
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
    len(key, label, -20 * MM, 20 * MM, default, group)
}

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "pin_pitch",
    "row_a_y",
    "row_b_y",
    "pin_drill",
    "pin_pad",
    "tail_length",
    "shield_x",
    "shield_y",
    "shield_drill",
    "shield_pad",
    "peg_x",
    "peg_y",
    "peg_hole",
    "led_y",
];

fn description_with(presets: Vec<Preset>) -> Description {
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "variant".into(),
            label: "Jack variant".into(),
            help: None,
            ty: ParamType::Enum {
                choices: Variant::ALL
                    .iter()
                    .map(|(_, key, label)| Choice {
                        key: (*key).into(),
                        label: (*label).into(),
                    })
                    .collect(),
            },
            default: ParamValue::Text("shielded".into()),
            group: Some("body".into()),
            context: None,
            ..Param::BLANK
        },
        len(
            "body_width",
            "Body width",
            13 * MM,
            22 * MM,
            16 * MM,
            "body",
        ),
        len(
            "body_depth",
            "Body depth",
            13 * MM,
            30 * MM,
            16 * MM,
            "body",
        ),
        len(
            "body_height",
            "Body height",
            11 * MM,
            18 * MM,
            13_500_000,
            "body",
        ),
        len(
            "pin_pitch",
            "Signal pin horizontal pitch",
            MM,
            2 * MM,
            1_270_000,
            "pins",
        ),
        coord(
            "row_a_y",
            "Odd signal pin row y (pins 1, 3, 5, 7)",
            1_270_000,
            "pins",
        ),
        coord(
            "row_b_y",
            "Even signal pin row y (pins 2, 4, 6, 8)",
            3_810_000,
            "pins",
        ),
        len(
            "pin_drill",
            "Signal pin drill diameter",
            600 * UM,
            1_400_000,
            900 * UM,
            "pins",
        ),
        len(
            "pin_pad",
            "Signal pin pad diameter",
            1_100_000,
            2_200_000,
            1_550_000,
            "pins",
        ),
        len(
            "tail_length",
            "Through-hole pin length below board",
            1_500_000,
            6 * MM,
            3_200_000,
            "pins",
        ),
        len(
            "shield_x",
            "Shield post |x|",
            6 * MM,
            11 * MM,
            7_850_000,
            "shield",
        )
        .visible_unless("variant", &["unshielded"]),
        coord("shield_y", "Shield post y", -2_540_000, "shield")
            .visible_unless("variant", &["unshielded"]),
        len(
            "shield_drill",
            "Shield post drill diameter",
            MM,
            2_500_000,
            1_600_000,
            "shield",
        )
        .visible_unless("variant", &["unshielded"]),
        len(
            "shield_pad",
            "Shield post pad diameter",
            1_600_000,
            3_600_000,
            2_600_000,
            "shield",
        )
        .visible_unless("variant", &["unshielded"]),
        len(
            "peg_x",
            "Alignment peg |x|",
            4 * MM,
            9 * MM,
            5_715_000,
            "mechanical",
        ),
        coord("peg_y", "Alignment peg y", -2_540_000, "mechanical"),
        len(
            "peg_hole",
            "Alignment peg hole diameter",
            1_500_000,
            4 * MM,
            3_250_000,
            "mechanical",
        ),
        coord("led_y", "Rear LED pin row y (MagJack)", 8_600_000, "leds")
            .visible_when_is("variant", &["magjack_led"]),
    ];
    let rules = vec![
        Rule {
            text: "Odd and even signal rows are separated and sit behind the front spring contacts"
                .into(),
            fields: vec!["row_a_y".into(), "row_b_y".into(), "body_depth".into()],
        },
        Rule {
            text: "Pad diameters exceed their drill diameters".into(),
            fields: vec![
                "pin_pad".into(),
                "pin_drill".into(),
                "shield_pad".into(),
                "shield_drill".into(),
            ],
        },
    ];
    let offer = PartOffer {
        families: vec!["modular_jack".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "rj45 jack".into(),
                "ethernet jack".into(),
                "8p8c modular jack".into(),
                "magjack".into(),
            ],
            examples: vec!["rj45 magjack with leds".into()],
        }],
        instance_fields: Vec::new(),
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "rj45".into(),
            version: VERSION,
            title: "RJ45 8P8C modular jacks".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make an RJ45 8P8C modular jack".into()),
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
    variant: Variant,
    body_w: i64,
    body_d: i64,
    body_h: i64,
    pin_pitch: i64,
    row_a_y: i64,
    row_b_y: i64,
    pin_drill: i64,
    pin_pad: i64,
    tail_len: i64,
    shield_x: i64,
    shield_y: i64,
    shield_drill: i64,
    shield_pad: i64,
    peg_x: i64,
    peg_y: i64,
    peg_hole: i64,
    led_y: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

impl Dims {
    /// Pin k (1..=8): x = (k - 4.5) * pin_pitch = (2*k - 9) * pin_pitch / 2.
    fn pin_x(&self, k: i64) -> i64 {
        div_round((2 * k - 9) * self.pin_pitch, 2).unwrap_or(0)
    }

    fn pin_y(&self, k: i64) -> i64 {
        if k % 2 == 1 {
            self.row_a_y
        } else {
            self.row_b_y
        }
    }

    fn peg_d(&self) -> i64 {
        (self.peg_hole - 250_000).max(1_000_000)
    }

    fn envelope(&self) -> [i64; 3] {
        let mut rx = half(self.body_w).max(self.peg_x + half(self.peg_d()));
        let mut ry = half(self.body_d)
            .max(self.row_a_y.abs() + half(PIN_WIDTH_NM))
            .max(self.row_b_y.abs() + half(PIN_WIDTH_NM))
            .max(self.peg_y.abs() + half(self.peg_d()));
        if self.variant.shielded() {
            rx = rx.max(self.shield_x + half(SHIELD_POST_WX_NM));
            ry = ry.max(self.shield_y.abs() + half(SHIELD_POST_WY_NM));
        }
        if self.variant.has_leds() {
            ry = ry.max(self.led_y.abs() + half(PIN_WIDTH_NM));
        }
        [2 * rx, 2 * ry, self.body_h]
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let variant_str = args.text("variant").map_err(one)?;
    let variant = Variant::of(variant_str).ok_or_else(|| {
        vec![problem(
            "param.out_of_range",
            "variant",
            format!("Unknown RJ45 variant '{variant_str}'."),
        )]
    })?;
    let d = Dims {
        variant,
        body_w: int("body_width")?,
        body_d: int("body_depth")?,
        body_h: int("body_height")?,
        pin_pitch: int("pin_pitch")?,
        row_a_y: int("row_a_y")?,
        row_b_y: int("row_b_y")?,
        pin_drill: int("pin_drill")?,
        pin_pad: int("pin_pad")?,
        tail_len: int("tail_length")?,
        shield_x: int("shield_x")?,
        shield_y: int("shield_y")?,
        shield_drill: int("shield_drill")?,
        shield_pad: int("shield_pad")?,
        peg_x: int("peg_x")?,
        peg_y: int("peg_y")?,
        peg_hole: int("peg_hole")?,
        led_y: int("led_y")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, msg: &str| {
        problems.push(problem("param.inconsistent", field, msg.to_string()));
    };
    if d.pin_drill >= d.pin_pad {
        refuse(
            "pin_pad",
            "Signal pad diameter must exceed signal drill diameter.",
        );
    }
    if d.variant.shielded() && d.shield_drill >= d.shield_pad {
        refuse(
            "shield_pad",
            "Shield pad diameter must exceed shield drill diameter.",
        );
    }
    let spring_rear = -half(d.body_d) + 8_600_000;
    if d.row_a_y <= spring_rear + 300_000 {
        refuse(
            "row_a_y",
            "Odd signal pin row must sit behind the front cavity spring contacts.",
        );
    }
    if (d.row_b_y - d.row_a_y).abs() < d.pin_pad {
        refuse("row_b_y", "Staggered signal pin rows overlap.");
    }
    if d.variant.has_leds() && d.led_y <= d.row_b_y + d.pin_pad {
        refuse(
            "led_y",
            "LED pin row must sit behind the rear signal pin row.",
        );
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn tht_pad(key: &str, at: [i64; 2], pad_d: i64, drill_d: i64, square: bool) -> Pad {
    Pad {
        key: key.into(),
        terminal: key.into(),
        shape: if square {
            PadShape::Rect {
                size: [pad_d, pad_d],
            }
        } else {
            PadShape::Circle { diameter_nm: pad_d }
        },
        at,
        rot_mdeg: 0,
        side: Side::Top,
        hole: Some(Hole {
            shape: HoleShape::Round {
                diameter_nm: drill_d,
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

fn pads(d: &Dims) -> Vec<Pad> {
    let mut out: Vec<Pad> = (1..=8)
        .map(|k| {
            tht_pad(
                &k.to_string(),
                [d.pin_x(k), d.pin_y(k)],
                d.pin_pad,
                d.pin_drill,
                k == 1,
            )
        })
        .collect();
    if d.variant.has_leds() {
        for (i, x) in LED_X.iter().enumerate() {
            out.push(tht_pad(
                &(9 + i).to_string(),
                [*x, d.led_y],
                d.pin_pad,
                d.pin_drill,
                false,
            ));
        }
    }
    if d.variant.shielded() {
        out.push(tht_pad(
            "SH1",
            [-d.shield_x, d.shield_y],
            d.shield_pad,
            d.shield_drill,
            false,
        ));
        out.push(tht_pad(
            "SH2",
            [d.shield_x, d.shield_y],
            d.shield_pad,
            d.shield_drill,
            false,
        ));
    }
    for (key, x) in [("H1", -d.peg_x), ("H2", d.peg_x)] {
        out.push(Pad {
            key: key.into(),
            terminal: String::new(),
            shape: PadShape::Circle {
                diameter_nm: d.peg_hole,
            },
            at: [x, d.peg_y],
            rot_mdeg: 0,
            side: Side::Top,
            hole: Some(Hole {
                shape: HoleShape::Round {
                    diameter_nm: d.peg_hole,
                },
                plated: false,
                offset: None,
            }),
            mask: Opening::Default,
            paste: Opening::None,
            number: Some(String::new()),
            kind: None,
        });
    }
    out
}

fn symbol(variant: Variant) -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let bottom = -9 * m;
    sym.shape(
        Primitive::Rect {
            min: [-3 * m, bottom],
            max: [3 * m, m],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    sym.labels(m, bottom);
    for k in 0..8 {
        sym.pins.push(SymbolPin {
            terminal: (k + 1).to_string(),
            at: [-5 * m, -k * m],
            length_nm: 2 * m,
            rot_mdeg: RIGHT,
            show_name: true,
            show_number: true,
        });
    }
    if variant.has_leds() {
        for k in 0..4 {
            sym.pins.push(SymbolPin {
                terminal: (9 + k).to_string(),
                at: [5 * m, -(k * 2) * m],
                length_nm: 2 * m,
                rot_mdeg: LEFT,
                show_name: true,
                show_number: true,
            });
        }
    }
    if variant.shielded() {
        sym.pins.push(SymbolPin {
            terminal: "SHIELD".into(),
            at: [0, bottom - m],
            length_nm: m,
            rot_mdeg: UP,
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
    set("shield_t", 300_000);
    set("pin_pitch", d.pin_pitch);
    set("row_a_y", d.row_a_y);
    set("row_b_y", d.row_b_y);
    set("pin_w", PIN_WIDTH_NM);
    set("tail_len", d.tail_len);
    set("peg_x", d.peg_x);
    set("peg_y", d.peg_y);
    set("peg_d", d.peg_d());
    set("peg_len", 3_000_000);
    if d.variant.shielded() {
        set("sh_x", d.shield_x);
        set("sh_y", d.shield_y);
        set("sh_wx", SHIELD_POST_WX_NM);
        set("sh_wy", SHIELD_POST_WY_NM);
    }
    if d.variant.has_leds() {
        set("led_y", d.led_y);
        set("led_x1", LED_X[0]);
        set("led_x2", LED_X[1]);
        set("led_x3", LED_X[2]);
        set("led_x4", LED_X[3]);
    }
    let asset = match d.variant {
        Variant::Shielded => parts::RJ45_SHIELDED,
        Variant::MagjackLed => parts::RJ45_MAGJACK_LED,
        Variant::Unshielded => parts::RJ45_UNSHIELDED,
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// First-class external panel I/O mating port at the front 8P8C modular opening.
fn opening_port(d: &Dims) -> MatingPort {
    let front_y = -half(d.body_d);
    let z_bottom = 1_500_000;
    let z_top = 11_700_000.min(d.body_h - 300_000);
    let origin_z = half(z_bottom + z_top);
    let aperture_h = (z_top - z_bottom).max(6_800_000);
    let engagement_nm = 11_200_000.min((d.body_d - 1_000_000).max(4_000_000));
    let contact_y = front_y + 5_800_000;
    let contacts = (1..=8)
        .map(|k| {
            let index = u32::try_from(k).unwrap_or(u32::MAX);
            ports::contact(index, k.to_string(), [d.pin_x(k), contact_y, 3_500_000])
        })
        .collect();
    ports::panel_io(PanelIoSpec {
        name: "opening".into(),
        frame: ports::frame([0, front_y, origin_z], ports::NEG_Y, ports::POS_X),
        standard: "rj45".into(),
        gender: PortGender::Female,
        keying: Keying::Polarized,
        engagement_nm,
        keepout: Some(ports::keepout([11_800_000, aperture_h], 300_000, 20 * MM)),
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
                d.pin_x(1)
                    - half(d.pin_pad)
                    - mask_expansion.max(0)
                    - land::SILK_PAD_CLEARANCE_NM
                    - 2 * PIN_ONE_DOT_RADIUS_NM,
                d.pin_y(1),
            ],
            radius_nm: PIN_ONE_DOT_RADIUS_NM,
        },
        stroke_nm: 0,
        fill: Fill::Solid,
    });

    let mut pkg_terminals: Vec<String> = (1..=8).map(|k| k.to_string()).collect();
    let mut leads: Vec<Lead> = (1..=8)
        .map(|k| Lead {
            key: k.to_string(),
            contact: [d.pin_x(k), d.pin_y(k), 0],
        })
        .collect();
    if d.variant.has_leds() {
        for (i, x) in LED_X.iter().enumerate() {
            let key = (9 + i).to_string();
            pkg_terminals.push(key.clone());
            leads.push(Lead {
                key,
                contact: [*x, d.led_y, 0],
            });
        }
    }
    if d.variant.shielded() {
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

    let component_part = request.scope == Scope::Component;
    let mut comp_terminals: Vec<Terminal> = (1..=8)
        .map(|k| Terminal {
            key: k.to_string(),
            name: format!("P{k}"),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        })
        .collect();
    if d.variant.has_leds() {
        for (i, name) in LED_NAMES.iter().enumerate() {
            comp_terminals.push(Terminal {
                key: (9 + i).to_string(),
                name: (*name).into(),
                direction: Direction::Passive,
                alternates: Vec::new(),
                drive: None,
                unconnected: None,
            });
        }
    }
    if d.variant.shielded() {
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
            name: "RJ45 8P8C modular jack".into(),
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(d.variant)),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "Mating 8P8C plug enters from −y; align front face flush with enclosure panel or PCB edge."
                .into(),
        ],
    })
}

impl Generator for Rj45 {
    fn describe() -> Description {
        description()
    }
    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
