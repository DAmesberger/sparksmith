//! The SMD crystal generator: 4-pad (2 crystal + 2 lid-GND) and 2-pad
//! surface-mount ceramic/metal-lid quartz crystals and resonators
//! (`3225`, `2520`, `2016`, `5032`, `3215`), as a symbol, package,
//! footprint and photorealistic 3D model.
//!
//! Frame: origin at the package centre, z = 0 the seating plane, length
//! along x and width along y. For 4-pad crystals, pads are numbered CCW
//! from bottom-left (Pin 1 at −x, −y): 1 = X1, 2 = GND, 3 = X2, 4 = GND
//! (Abracon ABM8/ABM10/ABM11 convention). For 2-pad crystals, Pin 1 is at
//! −x and Pin 2 at +x.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT, UP};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::units::{MM, UM, div_round, mm_text};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Component, Description, Direction, Effect, Fill, Footprint,
    Generation, Grammar, Graphic, InstanceField, Lead, Opening, Package, PackageGeometry, Pad,
    PadShape, Param, ParamType, ParamValue, PartOffer, Preset, Primitive, Problem, Request, Rule,
    Scope, Side, Symbol, SymbolPin, Terminal,
};
use sparksmith_generator_sdk::{Generator, export_generator};

const PRESETS: &str = include_str!("../presets.json");

/// The generator's version: 1, the first; 2 stops drawing the lid pin's
/// name, which landed inside the resonator body (the shield bar marks it).
const VERSION: u32 = 2;

const PIN_ONE_DOT_RADIUS_NM: i64 = 150_000;

pub struct SmdCrystal;

export_generator!(SmdCrystal);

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

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "land_x",
    "land_y",
    "land_width",
    "land_length",
    "term_x0",
    "term_y0",
];

fn description_with(presets: Vec<Preset>) -> Description {
    // Defaults: Abracon ABM8 (3225, 4-pad).
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "pads".into(),
            label: "Pad count".into(),
            help: Some("4-pad (2 crystal + 2 lid GND) or 2-pad (watch crystal)".into()),
            ty: ParamType::Enum {
                choices: vec![
                    v1::Choice {
                        key: "4".into(),
                        label: "4-pad (2 crystal + 2 lid GND)".into(),
                    },
                    v1::Choice {
                        key: "2".into(),
                        label: "2-pad (watch / tuning-fork crystal)".into(),
                    },
                ],
            },
            default: ParamValue::Text("4".into()),
            group: Some("package".into()),
            context: None,
            ..Param::BLANK
        },
        length(
            "body_length",
            "Body length (x)",
            [1_200 * UM, 12 * MM],
            3_200_000,
            "package",
        ),
        length(
            "body_width",
            "Body width (y)",
            [1_000 * UM, 10 * MM],
            2_500_000,
            "package",
        ),
        length(
            "height",
            "Seated height",
            [300 * UM, 5 * MM],
            800_000,
            "package",
        ),
        length(
            "land_x",
            "Land centre from middle (x)",
            [300 * UM, 6 * MM],
            1_150_000,
            "lands",
        ),
        length(
            "land_y",
            "Land centre from middle (y, 4-pad)",
            [0, 5 * MM],
            875_000,
            "lands",
        )
        .visible_when_is("pads", &["4"]),
        length(
            "land_width",
            "Land width (x)",
            [300 * UM, 5 * MM],
            1_300_000,
            "lands",
        ),
        length(
            "land_length",
            "Land length (y)",
            [300 * UM, 5 * MM],
            1_050_000,
            "lands",
        ),
        length(
            "term_x0",
            "Bottom electrode inner x edge",
            [150 * UM, 5 * MM],
            600_000,
            "terminals",
        ),
        length(
            "term_y0",
            "Bottom electrode inner y edge (4-pad)",
            [0, 4 * MM],
            400_000,
            "terminals",
        )
        .visible_when_is("pads", &["4"]),
    ];
    let rules = vec![
        Rule {
            text: "Pads must not overlap across the centreline; each pad contact sits inside its electrode".into(),
            fields: vec![
                "land_x".into(),
                "land_y".into(),
                "land_width".into(),
                "land_length".into(),
                "term_x0".into(),
                "term_y0".into(),
            ],
        },
        Rule {
            text: "Land contact centres lie inside the ceramic base outline".into(),
            fields: vec![
                "body_length".into(),
                "body_width".into(),
                "land_x".into(),
                "land_y".into(),
            ],
        },
    ];
    let offer = PartOffer {
        families: vec!["crystal".into(), "oscillator".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "smd crystal".into(),
                "quartz crystal".into(),
                "3225 crystal".into(),
                "2520 crystal".into(),
                "2016 crystal".into(),
                "3215 crystal".into(),
            ],
            examples: vec![
                "3225 4-pad crystal".into(),
                "3215 32.768 kHz crystal".into(),
            ],
        }],
        instance_fields: vec![InstanceField {
            standard_field: "Frequency".into(),
            when: v1::Params::new(),
        }],
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "smd-crystal".into(),
            version: VERSION,
            title: "SMD ceramic/metal-lid quartz crystals".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make an SMD quartz crystal".into()),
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
    four_pad: bool,
    bl: i64,
    bw: i64,
    h: i64,
    land_x: i64,
    land_y: i64,
    land_w: i64,
    land_l: i64,
    term_x0: i64,
    term_y0: i64,
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let four_pad = args.text("pads").map_err(one)? == "4";
    let d = Dims {
        four_pad,
        bl: int("body_length")?,
        bw: int("body_width")?,
        h: int("height")?,
        land_x: int("land_x")?,
        land_y: int("land_y")?,
        land_w: int("land_width")?,
        land_l: int("land_length")?,
        term_x0: int("term_x0")?,
        term_y0: int("term_y0")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, message: String| {
        problems.push(problem("param.inconsistent", field, message));
    };
    let hx = half(d.bl);
    let hy = half(d.bw);
    if d.land_x <= half(d.land_w) {
        refuse(
            "land_x",
            format!(
                "Lands {} wide at ±{} overlap across x = 0.",
                mm_text(d.land_w),
                mm_text(d.land_x)
            ),
        );
    }
    if d.land_x >= hx - 120 * UM {
        refuse(
            "land_x",
            format!(
                "Land centre ±{} must sit inside the {} body length with room for the seal rim.",
                mm_text(d.land_x),
                mm_text(d.bl)
            ),
        );
    }
    if d.term_x0 >= d.land_x - 30 * UM {
        refuse(
            "term_x0",
            format!(
                "Electrode inner edge {} must stay inside land centre {}.",
                mm_text(d.term_x0),
                mm_text(d.land_x)
            ),
        );
    }
    if d.four_pad {
        if d.land_y <= half(d.land_l) {
            refuse(
                "land_y",
                format!(
                    "4-pad lands {} long at ±{} overlap across y = 0.",
                    mm_text(d.land_l),
                    mm_text(d.land_y)
                ),
            );
        }
        if d.land_y >= hy - 120 * UM {
            refuse(
                "land_y",
                format!(
                    "Land centre ±{} must sit inside the {} body width with room for the seal rim.",
                    mm_text(d.land_y),
                    mm_text(d.bw)
                ),
            );
        }
        if d.term_y0 <= 0 || d.term_y0 >= d.land_y - 30 * UM {
            refuse(
                "term_y0",
                format!(
                    "4-pad electrode inner y edge {} must be positive and inside land centre {}.",
                    mm_text(d.term_y0),
                    mm_text(d.land_y)
                ),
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
    let mk = |key: &str, at: [i64; 2]| Pad {
        key: key.into(),
        terminal: key.into(),
        shape: PadShape::Rect {
            size: [d.land_w, d.land_l],
        },
        at,
        rot_mdeg: 0,
        side: Side::Top,
        hole: None,
        mask: Opening::Default,
        paste: Opening::Default,
        number: None,
        kind: None,
    };
    if d.four_pad {
        vec![
            mk("1", [-d.land_x, -d.land_y]),
            mk("2", [d.land_x, -d.land_y]),
            mk("3", [d.land_x, d.land_y]),
            mk("4", [-d.land_x, d.land_y]),
        ]
    } else {
        vec![mk("1", [-d.land_x, 0]), mk("2", [d.land_x, 0])]
    }
}

/// Classic IEEE/IEC crystal schematic symbol: parallel plates flanking a
/// central quartz resonator body, with an optional bottom GND lid shield pin.
fn symbol(four_pad: bool) -> Symbol {
    let m = draw::MODULE_NM;
    let mut sym = Drawing::default();
    let plate_x = m * 3 / 5;
    let box_x = m / 3;
    let box_y = m * 4 / 5;
    let plate_y = m * 3 / 5;
    // Central quartz resonator rectangle.
    sym.shape(
        Primitive::Rect {
            min: [-box_x, -box_y],
            max: [box_x, box_y],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    // Left and right electrode plates.
    sym.line([-plate_x, -plate_y], [-plate_x, plate_y]);
    sym.line([plate_x, -plate_y], [plate_x, plate_y]);
    // Short lead-in stubs from pins to plates.
    sym.line([-m, 0], [-plate_x, 0]);
    sym.line([plate_x, 0], [m, 0]);

    let bottom = if four_pad { -2 * m } else { -m };
    sym.labels(m, bottom);

    sym.pins.push(SymbolPin {
        terminal: "1".into(),
        at: [-2 * m, 0],
        length_nm: m,
        rot_mdeg: RIGHT,
        show_name: false,
        show_number: true,
    });
    let right_key = if four_pad { "3" } else { "2" };
    sym.pins.push(SymbolPin {
        terminal: right_key.into(),
        at: [2 * m, 0],
        length_nm: m,
        rot_mdeg: LEFT,
        show_name: false,
        show_number: true,
    });
    if four_pad {
        // Lid ground shield bar + pin at bottom. The pin's name would be
        // drawn at its inner end, inside the resonator body, so it is not
        // shown: the shield bar is the IEC mark of the case connection, and
        // the terminal stays named GND.
        sym.line([-plate_x, -m], [plate_x, -m]);
        sym.pins.push(SymbolPin {
            terminal: "GND".into(),
            at: [0, -2 * m],
            length_nm: m,
            rot_mdeg: UP,
            show_name: false,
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
    let hx = half(d.bl);
    let hy = half(d.bw);
    let small = d.bl.min(d.bw);
    let base_height = d.h * 52 / 100;
    let step_h = (base_height / 7).clamp(40 * UM, 80 * UM);
    let seal_height = (d.h / 16).clamp(35 * UM, 60 * UM);
    let seal_inset = (small / 80).clamp(20 * UM, 40 * UM);
    let margin_x = hx - d.land_x;
    let margin_y = if d.four_pad { hy - d.land_y } else { hy };
    let seal_width = (margin_x.min(margin_y) - seal_inset - 40 * UM).clamp(40 * UM, 100 * UM);
    let lid_inset = seal_inset + seal_width * 9 / 10;
    let lid_avail = d.h - base_height - seal_height;
    let lid_bevel = (lid_avail * 32 / 100).clamp(50 * UM, 140 * UM);
    let term_h = (d.h / 16).clamp(35 * UM, 60 * UM);
    let cast_depth = (small / 25).clamp(60 * UM, 130 * UM);
    let pin1_chamfer = (small / 10).clamp(140 * UM, 300 * UM);
    let pin1_dot_d = (small / 8).clamp(200 * UM, 420 * UM);
    let pin1_dot_inset = pin1_dot_d * 11 / 10;

    set("body_length", d.bl);
    set("body_width", d.bw);
    set("height", d.h);
    set("base_height", base_height);
    set("step_h", step_h);
    set("seal_height", seal_height);
    set("seal_inset", seal_inset);
    set("seal_width", seal_width);
    set("lid_inset", lid_inset);
    set("lid_bevel", lid_bevel);
    set("term_x0", d.term_x0);
    set("term_x1", hx);
    set("term_h", term_h);
    set("cast_depth", cast_depth);
    set("pad_x", d.land_x);
    set("pin1_chamfer", pin1_chamfer);
    set("pin1_dot_d", pin1_dot_d);
    set("pin1_dot_inset", pin1_dot_inset);

    if d.four_pad {
        set("term_y0", d.term_y0);
        set("term_y1", hy);
        set("pad_y", d.land_y);
        v1::Model::PartFile {
            asset: parts::CRYSTAL_4PAD.into(),
            values,
        }
    } else {
        set("term_y", hy - 50 * UM);
        v1::Model::PartFile {
            asset: parts::CRYSTAL_2PAD.into(),
            values,
        }
    }
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = pads(&d);
    let body = Box2::centred([0, 0], [d.bl, d.bw]);
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    // Crisp Pin-1 silkscreen dot outside Pad 1 (−x side).
    if let Some(first) = pads.first() {
        let half_w = land::pad_box(first).size()[0] / 2;
        silk.push(Graphic {
            key: "pin1".into(),
            shape: Primitive::Circle {
                center: [
                    first.at[0]
                        - half_w
                        - mask_expansion.max(0)
                        - land::SILK_PAD_CLEARANCE_NM
                        - 2 * PIN_ONE_DOT_RADIUS_NM,
                    first.at[1],
                ],
                radius_nm: PIN_ONE_DOT_RADIUS_NM,
            },
            stroke_nm: 0,
            fill: Fill::Solid,
        });
    }
    let keys: Vec<String> = pads.iter().map(|p| p.key.clone()).collect();
    let leads: Vec<Lead> = pads
        .iter()
        .map(|p| Lead {
            key: p.key.clone(),
            contact: [p.at[0], p.at[1], 0],
        })
        .collect();
    let package = Package {
        ports: Vec::new(),
        terminals: keys.clone(),
        geometry: PackageGeometry {
            envelope_nm: [d.bl, d.bw, d.h],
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
    let name = format!(
        "SMD crystal {} × {} mm ({}-pad)",
        mm_text(d.bl).trim_end_matches(" mm"),
        mm_text(d.bw).trim_end_matches(" mm"),
        if d.four_pad { 4 } else { 2 },
    );
    let terminals = if d.four_pad {
        vec![
            Terminal {
                key: "1".into(),
                name: "X1".into(),
                direction: Direction::Passive,
                alternates: Vec::new(),
                drive: None,
                unconnected: None,
            },
            Terminal {
                key: "3".into(),
                name: "X2".into(),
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
        ]
    } else {
        vec![
            Terminal {
                key: "1".into(),
                name: "X1".into(),
                direction: Direction::Passive,
                alternates: Vec::new(),
                drive: None,
                unconnected: None,
            },
            Terminal {
                key: "2".into(),
                name: "X2".into(),
                direction: Direction::Passive,
                alternates: Vec::new(),
                drive: None,
                unconnected: None,
            },
        ]
    };
    let binding = if component_part {
        if d.four_pad {
            vec![
                BindingEntry {
                    package_terminal: "1".into(),
                    terminal: "1".into(),
                },
                BindingEntry {
                    package_terminal: "2".into(),
                    terminal: "GND".into(),
                },
                BindingEntry {
                    package_terminal: "3".into(),
                    terminal: "3".into(),
                },
                BindingEntry {
                    package_terminal: "4".into(),
                    terminal: "GND".into(),
                },
            ]
        } else {
            vec![
                BindingEntry {
                    package_terminal: "1".into(),
                    terminal: "1".into(),
                },
                BindingEntry {
                    package_terminal: "2".into(),
                    terminal: "2".into(),
                },
            ]
        }
    } else {
        Vec::new()
    };
    Ok(Generation {
        orderable: Vec::new(),
        marking: None,
        component: component_part.then(|| Component {
            ties: Default::default(),
            assembly: Default::default(),
            terminals,
            prefix: "Y".into(),
            name,
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(d.four_pad)),
        package,
        footprint,
        binding,
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: vec![
            "Ceramic/metal-lid SMD crystal with stepped dark alumina base, gold castellation electrodes, AuSn seam-seal rim, chamfered nickel-silver lid, and Pin-1 laser index aligned with Pad 1."
                .into(),
        ],
    })
}

impl Generator for SmdCrystal {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
