//! The usb-micro-b generator: surface-mount and hybrid Micro-USB-B receptacles
//! as a symbol, package, footprint and photorealistic 3D model.
//!
//! Frame: x = 0 is the receptacle centerline, mating plug enters from −y,
//! z = 0 is the seating plane. Looking from top with mating entry at −y,
//! Pin 1 (VBUS) is at +2·pitch (+1.30 mm) and Pin 5 (GND) at −2·pitch (−1.30 mm).
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, RIGHT, UP};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::units::{MM, UM, div_round};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Choice, Component, Description, Direction, Effect, Fill,
    Footprint, Generation, Grammar, Hole, HoleShape, Lead, Opening, Package, PackageGeometry, Pad,
    PadShape, Param, ParamType, ParamValue, PartOffer, Preset, Primitive, Problem, Request, Rule,
    Scope, Side, Symbol, SymbolPin, Terminal,
};
use sparksmith_generator_sdk::{Generator, export_generator};

const PRESETS: &str = include_str!("../presets.json");
const VERSION: u32 = 1;
const SIGNALS: [&str; 5] = ["VBUS", "D-", "D+", "ID", "GND"];
const PIN_ONE_DOT_RADIUS_NM: i64 = 180_000;

pub struct UsbMicroB;

export_generator!(UsbMicroB);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mount {
    Hybrid,
    Smd,
}

impl Mount {
    const ALL: [(Self, &'static str, &'static str); 2] = [
        (
            Self::Hybrid,
            "hybrid",
            "Hybrid (SMD signal + THT shield slots)",
        ),
        (
            Self::Smd,
            "smd",
            "Surface-mount (SMD signal + SMD shield feet)",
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

fn coord(key: &str, label: &str, default: i64, group: &str) -> Param {
    len(key, label, -15 * MM, 15 * MM, default, group)
}

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "shell_bot_width",
    "shell_thickness",
    "bevel_height",
    "front_y",
    "pitch",
    "sig_pad_y",
    "sig_pad_w",
    "sig_pad_l",
    "s_front_x",
    "s_front_y",
    "s_front_pad_w",
    "s_front_pad_l",
    "s_front_slot_w",
    "s_front_slot_l",
    "s_rear_x",
    "s_rear_y",
    "s_rear_pad_w",
    "s_rear_pad_l",
    "s_rear_slot_w",
    "s_rear_slot_l",
    "stake_length",
];

fn description_with(presets: Vec<Preset>) -> Description {
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "mount".into(),
            label: "Shield mounting style".into(),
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
            default: ParamValue::Text("hybrid".into()),
            group: Some("shell".into()),
            context: None,
            ..Param::BLANK
        },
        len(
            "shell_width",
            "Shell top outer width",
            6 * MM,
            10 * MM,
            7_500_000,
            "shell",
        ),
        len(
            "shell_bot_width",
            "Shell bottom beveled width",
            4_500_000,
            9 * MM,
            5_800_000,
            "shell",
        ),
        len(
            "shell_depth",
            "Shell depth",
            3_500_000,
            9 * MM,
            5 * MM,
            "shell",
        ),
        len(
            "shell_height",
            "Shell height",
            1_800_000,
            4 * MM,
            2_450_000,
            "shell",
        ),
        len(
            "shell_thickness",
            "Shell sheet thickness",
            150 * UM,
            500 * UM,
            250 * UM,
            "shell",
        ),
        len(
            "bevel_height",
            "Lower trapezoidal bevel height",
            400 * UM,
            1_400_000,
            750 * UM,
            "shell",
        ),
        coord("front_y", "Shell front face y", -2_500_000, "shell"),
        len(
            "pitch",
            "Signal contact pitch",
            500 * UM,
            MM,
            650 * UM,
            "contacts",
        ),
        coord(
            "sig_pad_y",
            "Signal land row center y",
            2_400_000,
            "contacts",
        ),
        len(
            "sig_pad_w",
            "Signal land width",
            200 * UM,
            600 * UM,
            400 * UM,
            "contacts",
        ),
        len(
            "sig_pad_l",
            "Signal land length",
            700 * UM,
            2_500_000,
            1_350_000,
            "contacts",
        ),
        len(
            "s_front_x",
            "Front shield tab |x|",
            2_500_000,
            6 * MM,
            3_650_000,
            "shield",
        ),
        coord("s_front_y", "Front shield tab y", -600_000, "shield"),
        len(
            "s_front_pad_w",
            "Front shield pad width (x)",
            600 * UM,
            3 * MM,
            1_100_000,
            "shield",
        ),
        len(
            "s_front_pad_l",
            "Front shield pad length (y)",
            800 * UM,
            3_500_000,
            1_900_000,
            "shield",
        ),
        len(
            "s_front_slot_w",
            "Front shield slot width (x)",
            300 * UM,
            1_500_000,
            550 * UM,
            "shield",
        )
        .visible_when_is("mount", &["hybrid"]),
        len(
            "s_front_slot_l",
            "Front shield slot length (y)",
            600 * UM,
            2_800_000,
            1_350_000,
            "shield",
        )
        .visible_when_is("mount", &["hybrid"]),
        len(
            "s_rear_x",
            "Rear shield tab |x|",
            2_500_000,
            6 * MM,
            3_650_000,
            "shield",
        ),
        coord("s_rear_y", "Rear shield tab y", 1_800_000, "shield"),
        len(
            "s_rear_pad_w",
            "Rear shield pad width (x)",
            600 * UM,
            3 * MM,
            1_100_000,
            "shield",
        ),
        len(
            "s_rear_pad_l",
            "Rear shield pad length (y)",
            800 * UM,
            3_500_000,
            1_900_000,
            "shield",
        ),
        len(
            "s_rear_slot_w",
            "Rear shield slot width (x)",
            300 * UM,
            1_500_000,
            550 * UM,
            "shield",
        )
        .visible_when_is("mount", &["hybrid"]),
        len(
            "s_rear_slot_l",
            "Rear shield slot length (y)",
            600 * UM,
            2_800_000,
            1_350_000,
            "shield",
        )
        .visible_when_is("mount", &["hybrid"]),
        len(
            "stake_length",
            "Shield stake length (hybrid) or foot thickness (SMD)",
            150 * UM,
            2_500_000,
            850 * UM,
            "shield",
        ),
    ];
    let rules = vec![
        Rule {
            text: "Signal pad width < pitch; five contacts fit inside the shell".into(),
            fields: vec!["sig_pad_w".into(), "pitch".into(), "shell_bot_width".into()],
        },
        Rule {
            text: "Shield pads stay clear of the five signal pads".into(),
            fields: vec!["s_rear_x".into(), "s_rear_pad_w".into(), "pitch".into()],
        },
    ];
    let offer = PartOffer {
        families: vec!["usb_connector".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "micro usb receptacle".into(),
                "usb micro b".into(),
                "micro-usb-b".into(),
            ],
            examples: vec!["micro-usb-b receptacle".into()],
        }],
        instance_fields: Vec::new(),
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "usb-micro-b".into(),
            version: VERSION,
            title: "Micro-USB-B receptacles".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make a Micro-USB-B receptacle".into()),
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
    shell_w: i64,
    shell_bot_w: i64,
    shell_d: i64,
    shell_h: i64,
    shell_t: i64,
    bevel_h: i64,
    front_y: i64,
    pitch: i64,
    sig_pad_y: i64,
    sig_pad_w: i64,
    sig_pad_l: i64,
    s_front_x: i64,
    s_front_y: i64,
    s_front_pad: [i64; 2],
    s_front_slot: [i64; 2],
    s_rear_x: i64,
    s_rear_y: i64,
    s_rear_pad: [i64; 2],
    s_rear_slot: [i64; 2],
    stake_len: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

impl Dims {
    /// Pin k (1..=5): Pin 1 (VBUS) at +2*pitch, Pin 5 (GND) at -2*pitch.
    fn pin_x(&self, k: i64) -> i64 {
        (3 - k) * self.pitch
    }

    fn tail_w(&self) -> i64 {
        (self.sig_pad_w - 140_000).max(180_000)
    }

    fn tail_y0(&self) -> i64 {
        let rear = self.front_y + self.shell_d;
        (self.sig_pad_y - half(self.sig_pad_l) + 100_000).min(rear - 300_000)
    }

    fn tail_y1(&self) -> i64 {
        self.sig_pad_y + half(self.sig_pad_l) - 100_000
    }

    fn front_tab_size(&self) -> [i64; 2] {
        match self.mount {
            Mount::Hybrid => [
                (self.s_front_slot[0] - 200_000).clamp(250_000, 500_000),
                (self.s_front_slot[1] - 250_000).max(500_000),
            ],
            Mount::Smd => [
                (self.s_front_pad[0] - 200_000).max(400_000),
                (self.s_front_pad[1] - 200_000).max(500_000),
            ],
        }
    }

    fn rear_tab_size(&self) -> [i64; 2] {
        match self.mount {
            Mount::Hybrid => [
                (self.s_rear_slot[0] - 200_000).clamp(250_000, 500_000),
                (self.s_rear_slot[1] - 250_000).max(500_000),
            ],
            Mount::Smd => [
                (self.s_rear_pad[0] - 200_000).max(400_000),
                (self.s_rear_pad[1] - 200_000).max(500_000),
            ],
        }
    }

    fn envelope(&self) -> [i64; 3] {
        let ft = self.front_tab_size();
        let rt = self.rear_tab_size();
        // Front rolled lip flares +0.1 mm on each side in x and +0.1 mm in z.
        let rx = (half(self.shell_w) + 100_000)
            .max(self.s_front_x + half(ft[0]))
            .max(self.s_rear_x + half(rt[0]));
        let rear = self.front_y + self.shell_d;
        let ry = self
            .front_y
            .abs()
            .max(rear.abs())
            .max(self.tail_y1().abs())
            .max(self.s_front_y.abs() + half(ft[1]))
            .max(self.s_rear_y.abs() + half(rt[1]));
        [2 * rx, 2 * ry, self.shell_h + 100_000]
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
            format!("Unknown Micro-USB-B mount style '{mount_str}'."),
        )]
    })?;
    let d = Dims {
        mount,
        shell_w: int("shell_width")?,
        shell_bot_w: int("shell_bot_width")?,
        shell_d: int("shell_depth")?,
        shell_h: int("shell_height")?,
        shell_t: int("shell_thickness")?,
        bevel_h: int("bevel_height")?,
        front_y: int("front_y")?,
        pitch: int("pitch")?,
        sig_pad_y: int("sig_pad_y")?,
        sig_pad_w: int("sig_pad_w")?,
        sig_pad_l: int("sig_pad_l")?,
        s_front_x: int("s_front_x")?,
        s_front_y: int("s_front_y")?,
        s_front_pad: [int("s_front_pad_w")?, int("s_front_pad_l")?],
        s_front_slot: [int("s_front_slot_w")?, int("s_front_slot_l")?],
        s_rear_x: int("s_rear_x")?,
        s_rear_y: int("s_rear_y")?,
        s_rear_pad: [int("s_rear_pad_w")?, int("s_rear_pad_l")?],
        s_rear_slot: [int("s_rear_slot_w")?, int("s_rear_slot_l")?],
        stake_len: int("stake_length")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, msg: &str| {
        problems.push(problem("param.inconsistent", field, msg.to_string()));
    };
    if d.sig_pad_w >= d.pitch {
        refuse(
            "sig_pad_w",
            "Signal pad width must be narrower than contact pitch.",
        );
    }
    if d.shell_bot_w >= d.shell_w {
        refuse(
            "shell_bot_width",
            "Trapezoidal bottom width must be narrower than shell top width.",
        );
    }
    if 2 * d.pitch + half(d.sig_pad_w) >= half(d.shell_bot_w) {
        refuse(
            "pitch",
            "Five signal contacts do not fit inside the shell bottom width.",
        );
    }
    let sig_outer_x = 2 * d.pitch + half(d.sig_pad_w);
    if d.s_rear_x - half(d.s_rear_pad[0]) <= sig_outer_x + 200_000 {
        refuse(
            "s_rear_x",
            "Rear shield pads must stay clear of the outer signal pads.",
        );
    }
    if d.mount == Mount::Hybrid {
        if d.s_front_slot[0] >= d.s_front_pad[0] || d.s_front_slot[1] >= d.s_front_pad[1] {
            refuse(
                "s_front_slot_w",
                "Front shield slot must stay inside its copper pad.",
            );
        }
        if d.s_rear_slot[0] >= d.s_rear_pad[0] || d.s_rear_slot[1] >= d.s_rear_pad[1] {
            refuse(
                "s_rear_slot_w",
                "Rear shield slot must stay inside its copper pad.",
            );
        }
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn pads(d: &Dims) -> Vec<Pad> {
    let mut out: Vec<Pad> = (1..=5)
        .map(|k| Pad {
            key: k.to_string(),
            terminal: k.to_string(),
            shape: PadShape::Rect {
                size: [d.sig_pad_w, d.sig_pad_l],
            },
            at: [d.pin_x(k), d.sig_pad_y],
            rot_mdeg: 0,
            side: Side::Top,
            hole: None,
            mask: Opening::Default,
            paste: Opening::Default,
            number: None,
            kind: None,
        })
        .collect();
    let shield_pad =
        |key: &str, at: [i64; 2], pad_size: [i64; 2], slot_size: [i64; 2]| match d.mount {
            Mount::Hybrid => Pad {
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
            },
            Mount::Smd => Pad {
                key: key.into(),
                terminal: key.into(),
                shape: PadShape::Rect { size: pad_size },
                at,
                rot_mdeg: 0,
                side: Side::Top,
                hole: None,
                mask: Opening::Default,
                paste: Opening::Default,
                number: None,
                kind: None,
            },
        };
    out.push(shield_pad(
        "S1",
        [-d.s_front_x, d.s_front_y],
        d.s_front_pad,
        d.s_front_slot,
    ));
    out.push(shield_pad(
        "S2",
        [d.s_front_x, d.s_front_y],
        d.s_front_pad,
        d.s_front_slot,
    ));
    out.push(shield_pad(
        "S3",
        [-d.s_rear_x, d.s_rear_y],
        d.s_rear_pad,
        d.s_rear_slot,
    ));
    out.push(shield_pad(
        "S4",
        [d.s_rear_x, d.s_rear_y],
        d.s_rear_pad,
        d.s_rear_slot,
    ));
    out
}

fn symbol() -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let bottom = -6 * m;
    sym.shape(
        Primitive::Rect {
            min: [-3 * m, bottom],
            max: [3 * m, m],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    sym.labels(m, bottom);
    for k in 0..5 {
        sym.pins.push(SymbolPin {
            terminal: (k + 1).to_string(),
            at: [-5 * m, -k * m],
            length_nm: 2 * m,
            rot_mdeg: RIGHT,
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
    let ft = d.front_tab_size();
    let rt = d.rear_tab_size();
    set("shell_w", d.shell_w);
    set("shell_bot_w", d.shell_bot_w);
    set("shell_d", d.shell_d);
    set("shell_h", d.shell_h);
    set("shell_t", d.shell_t);
    set("bevel_h", d.bevel_h);
    set("front_y", d.front_y);
    set("pitch", d.pitch);
    set("tail_y0", d.tail_y0());
    set("tail_y1", d.tail_y1());
    set("tail_w", d.tail_w());
    set("tail_t", 140_000);
    set("s_front_x", d.s_front_x);
    set("s_front_y", d.s_front_y);
    set("s_front_wx", ft[0]);
    set("s_front_wy", ft[1]);
    set("s_rear_x", d.s_rear_x);
    set("s_rear_y", d.s_rear_y);
    set("s_rear_wx", rt[0]);
    set("s_rear_wy", rt[1]);
    set("stake_len", d.stake_len);
    let asset = match d.mount {
        Mount::Hybrid => parts::USB_MICRO_B_HYBRID,
        Mount::Smd => parts::USB_MICRO_B_SMD,
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = pads(&d);
    let body = Box2 {
        min: [-half(d.shell_w), d.front_y],
        max: [half(d.shell_w), d.front_y + d.shell_d],
    };
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    silk.push(v1::Graphic {
        key: "pin1".into(),
        shape: Primitive::Circle {
            center: [
                d.pin_x(1),
                d.sig_pad_y
                    + half(d.sig_pad_l)
                    + mask_expansion.max(0)
                    + land::SILK_PAD_CLEARANCE_NM
                    + 2 * PIN_ONE_DOT_RADIUS_NM,
            ],
            radius_nm: PIN_ONE_DOT_RADIUS_NM,
        },
        stroke_nm: 0,
        fill: Fill::Solid,
    });

    let mut pkg_terminals: Vec<String> = (1..=5).map(|k| k.to_string()).collect();
    pkg_terminals.extend(["S1", "S2", "S3", "S4"].iter().map(|s| (*s).into()));
    let mut leads: Vec<Lead> = (1..=5)
        .map(|k| Lead {
            key: k.to_string(),
            contact: [d.pin_x(k), d.sig_pad_y, 0],
        })
        .collect();
    leads.push(Lead {
        key: "S1".into(),
        contact: [-d.s_front_x, d.s_front_y, 0],
    });
    leads.push(Lead {
        key: "S2".into(),
        contact: [d.s_front_x, d.s_front_y, 0],
    });
    leads.push(Lead {
        key: "S3".into(),
        contact: [-d.s_rear_x, d.s_rear_y, 0],
    });
    leads.push(Lead {
        key: "S4".into(),
        contact: [d.s_rear_x, d.s_rear_y, 0],
    });

    let package = Package {
        ports: Vec::new(),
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
    let component_part = request.scope == Scope::Component;
    let mut comp_terminals: Vec<Terminal> = SIGNALS
        .iter()
        .enumerate()
        .map(|(i, name)| Terminal {
            key: (i + 1).to_string(),
            name: (*name).into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        })
        .collect();
    comp_terminals.push(Terminal {
        key: "SHIELD".into(),
        name: "SHIELD".into(),
        direction: Direction::Passive,
        alternates: Vec::new(),
        drive: None,
        unconnected: None,
    });
    let binding = if component_part {
        pkg_terminals
            .iter()
            .map(|k| BindingEntry {
                package_terminal: k.clone(),
                terminal: if k.starts_with('S') {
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
            name: "Micro-USB-B receptacle".into(),
            fields: Vec::new(),
        }),
        symbol: component_part.then(symbol),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "Mating plug enters from −y; align front rolled lip slightly overhanging the board edge."
                .into(),
        ],
    })
}

impl Generator for UsbMicroB {
    fn describe() -> Description {
        description()
    }
    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
