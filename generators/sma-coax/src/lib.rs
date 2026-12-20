//! The sma-coax generator: 50 Ω SMA RF coaxial connectors (edge-launch SMD
//! and vertical 5-pin PCB-mount THT) as a symbol, package, footprint and
//! photorealistic 3D model.
//!
//! Frame:
//! - Edge-launch: x = 0 is the coaxial centerline, y = 0 is the rear of the
//!   square flange (threaded barrel protrudes in −y off the PCB edge, RF and
//!   ground lands extend in +y onto the board), z = 0 is the seating plane.
//! - Vertical THT: (0, 0) is the center RF pin, four ground posts at
//!   (±post_pitch/2, ±post_pitch/2), threaded barrel rises along +z.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, UP};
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
const PIN_ONE_DOT_RADIUS_NM: i64 = 200_000;

pub struct SmaCoax;

export_generator!(SmaCoax);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mount {
    EdgeLaunch,
    VerticalTht,
}

impl Mount {
    const ALL: [(Self, &'static str, &'static str); 2] = [
        (Self::EdgeLaunch, "edge_launch", "Edge-launch (horizontal)"),
        (
            Self::VerticalTht,
            "vertical_tht",
            "Vertical PCB-mount (THT)",
        ),
    ];

    fn of(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map(|(m, _, _)| *m)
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

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "flange_depth",
    "barrel_od",
    "ptfe_od",
    "pin_diameter",
    "sig_pad_w",
    "sig_pad_l",
    "sig_pad_y",
    "leg_x",
    "leg_pad_w",
    "leg_pad_l",
    "leg_pad_y",
    "post_pitch",
    "pin_drill",
    "pin_pad",
    "post_drill",
    "post_pad",
    "tail_length",
];

fn description_with(presets: Vec<Preset>) -> Description {
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "mount".into(),
            label: "Mounting orientation".into(),
            help: None,
            ty: ParamType::Enum {
                choices: Mount::ALL
                    .iter()
                    .map(|(_, key, label)| Choice {
                        key: (*key).into(),
                        label: (*label).into(),
                    })
                    .collect(),
            },
            default: ParamValue::Text("edge_launch".into()),
            group: Some("body".into()),
            context: None,
            ..Param::BLANK
        },
        len(
            "flange_width",
            "Square flange width",
            5 * MM,
            14 * MM,
            6_350_000,
            "body",
        ),
        len(
            "flange_height",
            "Flange height (or base thickness for vertical)",
            MM,
            14 * MM,
            6_350_000,
            "body",
        ),
        len(
            "flange_depth",
            "Edge-launch flange depth",
            800 * UM,
            6 * MM,
            1_600_000,
            "body",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "barrel_od",
            "Threaded barrel outer diameter",
            4 * MM,
            10 * MM,
            6_250_000,
            "body",
        ),
        len(
            "barrel_length",
            "Threaded barrel length",
            4 * MM,
            16 * MM,
            9_500_000,
            "body",
        ),
        len(
            "ptfe_od",
            "PTFE insulator outer diameter",
            2 * MM,
            7 * MM,
            4_100_000,
            "body",
        ),
        len(
            "pin_diameter",
            "Gold center pin diameter",
            600 * UM,
            3 * MM,
            1_270_000,
            "body",
        ),
        len(
            "sig_pad_w",
            "Edge-launch RF pad width",
            400 * UM,
            3 * MM,
            1_100_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "sig_pad_l",
            "Edge-launch RF pad length",
            MM,
            8 * MM,
            3_800_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "sig_pad_y",
            "Edge-launch RF pad center y",
            600 * UM,
            8 * MM,
            2_100_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "leg_x",
            "Edge-launch ground leg center |x|",
            1_800_000,
            6 * MM,
            2_600_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "leg_pad_w",
            "Edge-launch ground pad width",
            600 * UM,
            4 * MM,
            1_500_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "leg_pad_l",
            "Edge-launch ground pad length",
            MM,
            8 * MM,
            4_200_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "leg_pad_y",
            "Edge-launch ground pad center y",
            600 * UM,
            8 * MM,
            2_200_000,
            "edge_lands",
        )
        .visible_when_is("mount", &["edge_launch"]),
        len(
            "post_pitch",
            "Vertical ground post pitch (x and y)",
            4_400_000,
            10 * MM,
            5_080_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
        len(
            "pin_drill",
            "Vertical center pin drill",
            800 * UM,
            2_500_000,
            1_300_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
        len(
            "pin_pad",
            "Vertical center pin pad diameter",
            1_200_000,
            4 * MM,
            2_100_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
        len(
            "post_drill",
            "Vertical ground post drill",
            900 * UM,
            3 * MM,
            1_500_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
        len(
            "post_pad",
            "Vertical ground post pad diameter",
            1_400_000,
            4_500_000,
            2_300_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
        len(
            "tail_length",
            "Vertical through-hole tail length",
            1_500_000,
            8 * MM,
            3_800_000,
            "tht_lands",
        )
        .visible_when_is("mount", &["vertical_tht"]),
    ];
    let rules = vec![
        Rule {
            text: "PTFE diameter fits inside the barrel; center pin fits inside PTFE".into(),
            fields: vec!["ptfe_od".into(), "barrel_od".into(), "pin_diameter".into()],
        },
        Rule {
            text: "Edge-launch pads stay clear of the flange (y > 0) and of each other".into(),
            fields: vec!["sig_pad_y".into(), "sig_pad_l".into(), "leg_x".into()],
        },
    ];
    let offer = PartOffer {
        families: vec!["rf_connector".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "sma connector".into(),
                "sma edge launch".into(),
                "sma rf jack".into(),
            ],
            examples: vec!["sma edge launch 50 ohm".into()],
        }],
        instance_fields: Vec::new(),
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "sma-coax".into(),
            version: VERSION,
            title: "SMA RF coaxial connectors".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make an SMA RF connector".into()),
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
    mount: Mount,
    flange_w: i64,
    flange_h: i64,
    flange_d: i64,
    barrel_od: i64,
    barrel_len: i64,
    ptfe_od: i64,
    pin_d: i64,
    sig_pad_w: i64,
    sig_pad_l: i64,
    sig_pad_y: i64,
    leg_x: i64,
    leg_pad_w: i64,
    leg_pad_l: i64,
    leg_pad_y: i64,
    post_pitch: i64,
    pin_drill: i64,
    pin_pad: i64,
    post_drill: i64,
    post_pad: i64,
    tail_len: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

impl Dims {
    fn barrel_root(&self) -> i64 {
        (self.barrel_od - 700_000).max(self.ptfe_od + 600_000)
    }

    fn sig_w(&self) -> i64 {
        (self.sig_pad_w - 300_000).clamp(500_000, self.pin_d)
    }

    fn sig_y0(&self) -> i64 {
        (self.sig_pad_y - half(self.sig_pad_l) + 100_000).max(150_000)
    }

    fn sig_y1(&self) -> i64 {
        self.sig_pad_y + half(self.sig_pad_l) - 100_000
    }

    fn leg_w(&self) -> i64 {
        (self.leg_pad_w - 300_000).max(700_000)
    }

    fn leg_y0(&self) -> i64 {
        (self.leg_pad_y - half(self.leg_pad_l) + 100_000).max(150_000)
    }

    fn leg_y1(&self) -> i64 {
        self.leg_pad_y + half(self.leg_pad_l) - 100_000
    }

    fn post_w(&self) -> i64 {
        (self.post_drill - 450_000).clamp(700_000, 1_200_000)
    }

    fn envelope(&self) -> [i64; 3] {
        match self.mount {
            Mount::EdgeLaunch => {
                let rx = half(self.flange_w)
                    .max(half(self.barrel_od))
                    .max(self.leg_x + half(self.leg_w()));
                let ry = (self.flange_d + self.barrel_len)
                    .max(self.sig_y1())
                    .max(self.leg_y1());
                [2 * rx, 2 * ry, self.flange_h]
            }
            Mount::VerticalTht => {
                let rx = half(self.flange_w)
                    .max(half(self.barrel_od))
                    .max(half(self.post_pitch) + half(self.post_w()));
                [2 * rx, 2 * rx, self.flange_h + self.barrel_len]
            }
        }
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let mount_str = args.text("mount").map_err(one)?;
    let mount = Mount::of(mount_str).ok_or_else(|| {
        vec![problem(
            "param.out_of_range",
            "mount",
            format!("Unknown SMA mounting orientation '{mount_str}'."),
        )]
    })?;
    let d = Dims {
        mount,
        flange_w: int("flange_width")?,
        flange_h: int("flange_height")?,
        flange_d: int("flange_depth")?,
        barrel_od: int("barrel_od")?,
        barrel_len: int("barrel_length")?,
        ptfe_od: int("ptfe_od")?,
        pin_d: int("pin_diameter")?,
        sig_pad_w: int("sig_pad_w")?,
        sig_pad_l: int("sig_pad_l")?,
        sig_pad_y: int("sig_pad_y")?,
        leg_x: int("leg_x")?,
        leg_pad_w: int("leg_pad_w")?,
        leg_pad_l: int("leg_pad_l")?,
        leg_pad_y: int("leg_pad_y")?,
        post_pitch: int("post_pitch")?,
        pin_drill: int("pin_drill")?,
        pin_pad: int("pin_pad")?,
        post_drill: int("post_drill")?,
        post_pad: int("post_pad")?,
        tail_len: int("tail_length")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, msg: &str| {
        problems.push(problem("param.inconsistent", field, msg.into()));
    };
    if d.ptfe_od + 1_000_000 > d.barrel_od {
        refuse(
            "ptfe_od",
            "PTFE outer diameter must fit inside the barrel wall.",
        );
    }
    if d.pin_d + 1_000_000 > d.ptfe_od {
        refuse(
            "pin_diameter",
            "Center pin must fit inside the PTFE dielectric.",
        );
    }
    if d.barrel_od > d.flange_w {
        refuse(
            "barrel_od",
            "Barrel outer diameter cannot exceed the square flange width.",
        );
    }
    match d.mount {
        Mount::EdgeLaunch => {
            if d.barrel_od > d.flange_h {
                refuse(
                    "flange_height",
                    "Edge-launch flange height must be at least barrel_od.",
                );
            }
            if d.sig_pad_y - half(d.sig_pad_l) <= 0 {
                refuse("sig_pad_y", "RF pad must sit behind the flange (y > 0).");
            }
            if d.leg_pad_y - half(d.leg_pad_l) <= 0 {
                refuse(
                    "leg_pad_y",
                    "Ground pads must sit behind the flange (y > 0).",
                );
            }
            if d.leg_x - half(d.leg_pad_w) <= half(d.sig_pad_w) + 200_000 {
                refuse("leg_x", "Ground pads must stay clear of the center RF pad.");
            }
        }
        Mount::VerticalTht => {
            let post_x = half(d.post_pitch);
            // Barrel 90-degree sector transverse reach is barrel_od/2 * 0.7071; keep post_x clear of it.
            let sector_max = (half(d.barrel_od) * 708) / 1000;
            if post_x <= sector_max + 150_000 {
                refuse(
                    "post_pitch",
                    "Vertical ground posts must lie outside the barrel sector clearance.",
                );
            }
            if d.pin_drill >= d.pin_pad || d.post_drill >= d.post_pad {
                refuse(
                    "pin_pad",
                    "Through-hole pad diameter must exceed its drill.",
                );
            }
        }
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn pads(d: &Dims) -> Vec<Pad> {
    match d.mount {
        Mount::EdgeLaunch => {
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
            vec![
                smd("1", [0, d.sig_pad_y], [d.sig_pad_w, d.sig_pad_l]),
                smd("2", [-d.leg_x, d.leg_pad_y], [d.leg_pad_w, d.leg_pad_l]),
                smd("3", [d.leg_x, d.leg_pad_y], [d.leg_pad_w, d.leg_pad_l]),
            ]
        }
        Mount::VerticalTht => {
            let tht = |key: &str, at: [i64; 2], pad_d: i64, drill_d: i64| Pad {
                key: key.into(),
                terminal: key.into(),
                shape: PadShape::Circle { diameter_nm: pad_d },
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
            };
            let px = half(d.post_pitch);
            vec![
                tht("1", [0, 0], d.pin_pad, d.pin_drill),
                tht("2", [-px, -px], d.post_pad, d.post_drill),
                tht("3", [px, -px], d.post_pad, d.post_drill),
                tht("4", [px, px], d.post_pad, d.post_drill),
                tht("5", [-px, px], d.post_pad, d.post_drill),
            ]
        }
    }
}

fn symbol() -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let bottom = -2 * m;
    sym.shape(
        Primitive::Rect {
            min: [-2 * m, bottom],
            max: [2 * m, 2 * m],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    sym.labels(2 * m, bottom);
    sym.pins.push(SymbolPin {
        terminal: "1".into(),
        at: [4 * m, 0],
        length_nm: 2 * m,
        rot_mdeg: LEFT,
        show_name: true,
        show_number: true,
    });
    sym.pins.push(SymbolPin {
        terminal: "GND".into(),
        at: [0, bottom - 2 * m],
        length_nm: 2 * m,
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
    set("flange_w", d.flange_w);
    set("flange_h", d.flange_h);
    set("barrel_od", d.barrel_od);
    set("barrel_root", d.barrel_root());
    set("ptfe_od", d.ptfe_od);
    set("pin_d", d.pin_d);
    let asset = match d.mount {
        Mount::EdgeLaunch => {
            set("flange_d", d.flange_d);
            set("barrel_len", d.barrel_len);
            set("sig_y0", d.sig_y0());
            set("sig_y1", d.sig_y1());
            set("sig_w", d.sig_w());
            set("sig_t", 350_000);
            set("leg_x", d.leg_x);
            set("leg_w", d.leg_w());
            set("leg_h", 1_200_000);
            set("leg_y0", d.leg_y0());
            set("leg_y1", d.leg_y1());
            set("leg_split", 0);
            parts::SMA_EDGE_LAUNCH
        }
        Mount::VerticalTht => {
            set("barrel_h", d.barrel_len);
            set("post_x", half(d.post_pitch));
            set("post_w", d.post_w());
            set("tail_len", d.tail_len);
            parts::SMA_VERTICAL_THT
        }
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// First-class external panel I/O mating port at the SMA coaxial aperture.
fn opening_port(d: &Dims) -> MatingPort {
    let (frame, rf_contact_pos) = match d.mount {
        Mount::EdgeLaunch => {
            let mouth_y = -(d.flange_d + d.barrel_len);
            let axis_z = half(d.flange_h);
            (
                ports::frame([0, mouth_y, axis_z], ports::NEG_Y, ports::POS_X),
                [0, mouth_y + 1_400_000, axis_z],
            )
        }
        Mount::VerticalTht => {
            let mouth_z = d.flange_h + d.barrel_len;
            (
                ports::frame([0, 0, mouth_z], ports::POS_Z, ports::POS_X),
                [0, 0, mouth_z - 1_400_000],
            )
        }
    };
    ports::panel_io(PanelIoSpec {
        name: "opening".into(),
        frame,
        standard: "sma".into(),
        gender: PortGender::Female,
        keying: Keying::FreeRotation,
        engagement_nm: d.barrel_len,
        keepout: Some(ports::keepout(
            [d.barrel_od, d.barrel_od],
            d.barrel_od / 2,
            15 * MM,
        )),
        contacts: vec![ports::contact(1, "1", rf_contact_pos)],
    })
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = pads(&d);
    let body = match d.mount {
        Mount::EdgeLaunch => Box2 {
            min: [-half(d.flange_w), -(d.flange_d + d.barrel_len)],
            max: [half(d.flange_w), 0],
        },
        Mount::VerticalTht => Box2 {
            min: [-half(d.flange_w), -half(d.flange_w)],
            max: [half(d.flange_w), half(d.flange_w)],
        },
    };
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    let pin1_dot = match d.mount {
        Mount::EdgeLaunch => [
            0,
            d.sig_pad_y
                + half(d.sig_pad_l)
                + mask_expansion.max(0)
                + land::SILK_PAD_CLEARANCE_NM
                + 2 * PIN_ONE_DOT_RADIUS_NM,
        ],
        Mount::VerticalTht => [
            0,
            half(d.flange_w) + land::SILK_PAD_CLEARANCE_NM + 2 * PIN_ONE_DOT_RADIUS_NM,
        ],
    };
    silk.push(v1::Graphic {
        key: "pin1".into(),
        shape: Primitive::Circle {
            center: pin1_dot,
            radius_nm: PIN_ONE_DOT_RADIUS_NM,
        },
        stroke_nm: 0,
        fill: Fill::Solid,
    });

    let (pkg_terminals, leads) = match d.mount {
        Mount::EdgeLaunch => (
            vec!["1".into(), "2".into(), "3".into()],
            vec![
                Lead {
                    key: "1".into(),
                    contact: [0, d.sig_pad_y, 0],
                },
                Lead {
                    key: "2".into(),
                    contact: [-d.leg_x, d.leg_pad_y, 0],
                },
                Lead {
                    key: "3".into(),
                    contact: [d.leg_x, d.leg_pad_y, 0],
                },
            ],
        ),
        Mount::VerticalTht => {
            let px = half(d.post_pitch);
            (
                vec!["1".into(), "2".into(), "3".into(), "4".into(), "5".into()],
                vec![
                    Lead {
                        key: "1".into(),
                        contact: [0, 0, 0],
                    },
                    Lead {
                        key: "2".into(),
                        contact: [-px, -px, 0],
                    },
                    Lead {
                        key: "3".into(),
                        contact: [px, -px, 0],
                    },
                    Lead {
                        key: "4".into(),
                        contact: [px, px, 0],
                    },
                    Lead {
                        key: "5".into(),
                        contact: [-px, px, 0],
                    },
                ],
            )
        }
    };

    let component_part = request.scope == Scope::Component;
    let comp_terminals = vec![
        Terminal {
            key: "1".into(),
            name: "RF".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        },
        Terminal {
            key: "GND".into(),
            name: "GND".into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        },
    ];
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
                terminal: if k == "1" { "1".into() } else { "GND".into() },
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
            name: "SMA RF connector, 50 ohm".into(),
            fields: Vec::new(),
        }),
        symbol: component_part.then(symbol),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "50 ohm SMA RF coaxial jack; stitch ground return vias tightly around the RF launch."
                .into(),
        ],
    })
}

impl Generator for SmaCoax {
    fn describe() -> Description {
        description()
    }
    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
