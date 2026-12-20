extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::units::{DEG, MM, div_round, mm_text};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Choice, Component, Description, Direction, Effect, Fill,
    Footprint, Generation, Grammar, Graphic, InstanceField, Lead, Opening, Package,
    PackageGeometry, Pad, PadShape, Param, ParamType, ParamValue, PartOffer, Preset, Primitive,
    Problem, Request, Rule, Scope, Side, Symbol, Terminal,
};

/// The starter rows, in nm, with their citations.
const PRESETS: &str = include_str!("../presets.json");

/// A chip size's recommended reflow lands, in nm: the body's nominal
/// length and width (the metric size code), and the lands' inner gap `a`,
/// outer span `b` and width `c`.
struct SizeLands {
    length: i64,
    width: i64,
    gap: i64,
    span: i64,
    land_width: i64,
}

/// Recommended reflow land patterns for rectangular chips, by size: the
/// middle of each range in Panasonic, "Surface Mount Resistors Land
/// Pattern", Recommended Land Pattern, rectangular type (a: gap between
/// the lands, b: outer span, c: land width), in the Panasonic chip
/// resistor data files (industrial.panasonic.com,
/// cdbs/www-data/pdf/RDN0000/AOA0000C90.pdf, 2014). Published by the
/// manufacturer for use in layouts, like a datasheet. 01005 there:
/// a 0.15–0.20, b 0.5–0.7, c 0.20–0.25 mm.
const SIZE_LANDS: [SizeLands; 10] = [
    // 0402 metric (01005): a 0.15–0.20, b 0.5–0.7, c 0.20–0.25.
    size_lands(400_000, 200_000, 175_000, 600_000, 225_000),
    // 0603 metric (0201): a 0.3–0.4, b 0.8–0.9, c 0.25–0.35.
    size_lands(600_000, 300_000, 350_000, 850_000, 300_000),
    // 1005 (0402): a 0.5–0.6, b 1.4–1.6, c 0.4–0.6.
    size_lands(1_000_000, 500_000, 550_000, 1_500_000, 500_000),
    // 1608 (0603): a 0.7–0.9, b 2.0–2.2, c 0.8–1.0.
    size_lands(1_600_000, 800_000, 800_000, 2_100_000, 900_000),
    // 2012 (0805): a 1.0–1.4, b 3.2–3.8, c 0.9–1.4.
    size_lands(2_000_000, 1_250_000, 1_200_000, 3_500_000, 1_150_000),
    // 3216 (1206): a 2.0–2.4, b 4.4–5.0, c 1.2–1.8.
    size_lands(3_200_000, 1_600_000, 2_200_000, 4_700_000, 1_500_000),
    // 3225 (1210): a 2.0–2.4, b 4.4–5.0, c 1.8–2.8.
    size_lands(3_200_000, 2_500_000, 2_200_000, 4_700_000, 2_300_000),
    // 4532 (1812): a 3.3–3.7, b 5.7–6.5, c 2.3–3.5.
    size_lands(4_500_000, 3_200_000, 3_500_000, 6_100_000, 2_900_000),
    // 5025 (2010): a 3.6–4.0, b 6.2–7.0, c 1.8–2.8.
    size_lands(5_000_000, 2_500_000, 3_800_000, 6_600_000, 2_300_000),
    // 6432 (2512): a 5.0–5.4, b 7.6–8.6, c 2.3–3.5.
    size_lands(6_400_000, 3_200_000, 5_200_000, 8_100_000, 2_900_000),
];

const fn size_lands(length: i64, width: i64, gap: i64, span: i64, land_width: i64) -> SizeLands {
    SizeLands {
        length,
        width,
        gap,
        span,
        land_width,
    }
}

/// How far a body may differ from a size's nominal length and width and
/// still take its lands: a series' nominal (a 3.1 mm 1206 resistor, a
/// 6.35 mm 2512) sits within this of the size code.
const SIZE_MATCH_NM: i64 = 150_000;

/// The recommended lands of the size a `length` × `width` body is, if it
/// is one of [`SIZE_LANDS`].
fn size_lands_of(length: i64, width: i64) -> Option<&'static SizeLands> {
    SIZE_LANDS.iter().find(|s| {
        (s.length - length).abs() <= SIZE_MATCH_NM && (s.width - width).abs() <= SIZE_MATCH_NM
    })
}

/// Bodies shorter than this that are no listed size take the small-chip
/// estimate ([`estimated_edges`]).
const SMALL_CHIP_LENGTH_NM: i64 = 1_600_000;

/// The outer and inner edge (from the centre) and width of the +x land a
/// body that is no listed size gets. From 1608 up, the host's original
/// estimate: termination + 0.6 mm by width + 0.2 mm, centred on the
/// termination. Below that a fixed 0.6 mm would swamp the part, so a land
/// follows the trend of [`SIZE_LANDS`]' small sizes: it reaches a quarter
/// of the body length past the body's end, starts at the termination's
/// inner edge and is as wide as the body (01005: 0.1 mm past the end, as
/// the table's middle span 0.6 mm).
fn estimated_edges(d: &Dims) -> Option<(i64, i64, i64)> {
    let end = div_round(d.length, 2)?;
    if d.length < SMALL_CHIP_LENGTH_NM {
        let toe = div_round(d.length, 4)?;
        Some((
            end.checked_add(toe)?,
            end.checked_sub(d.termination)?,
            d.width,
        ))
    } else {
        let x = div_round(d.length.checked_sub(d.termination)?, 2)?;
        let half = div_round(d.termination.checked_add(600_000)?, 2)?;
        Some((
            x.checked_add(half)?,
            x.checked_sub(half)?,
            d.width.checked_add(200_000)?,
        ))
    }
}

/// The generator's version (`Description::version`): 1, the first with a
/// 3D model; 2 marks an LED's pin 1 (its cathode) with a silkscreen dot;
/// 4 marks a resistor's value by the resistor code rule
/// ([`resistor_marking`]) and an LED's cathode on its top; 6 sets it at the height its preset gives
/// (`marking_height`).
/// 7: the SDK's pin table (`pin_table`) and part numbers
/// (`part_numbers`).
/// 10: estimated lands follow the manufacturer's recommended pattern for
/// the chip's size ([`SIZE_LANDS`]).
const VERSION: u32 = 10;

/// The longest chip left unmarked by the size rule: 0402 (1.0 mm) and
/// smaller chips carry no value code, as the chip-resistor data sheet the
/// presets cite marks them (Yageo RC_L: no marking on 0402 and smaller).
const UNMARKED_MAX_LENGTH_NM: i64 = 1_000_000;
/// The longest chip the size rule marks with three digits only: 0603
/// (1.6 mm); longer chips carry four digits at 1 % (the same data sheet).
const THREE_DIGIT_MAX_LENGTH_NM: i64 = 1_600_000;

/// An LED's cathode mark printed on its top: green, as chip LED data
/// sheets draw it (est. colour).
const CATHODE_MARK_COLOUR: [u8; 3] = [0x2e, 0x9e, 0x4f];

/// A resistor's value code as marking data: the IEC 60062 three-digit code
/// for any tolerance; four digits (`four`) or EIA-96 (`eia96`) where the
/// part's tolerance is 1 % or better and the value has that code, three
/// digits otherwise. The host fills the codes from each placed part's
/// Resistance and Tolerance; a value no code holds draws nothing.
fn resistor_code_line(code: &str) -> Option<String> {
    let three = "field:Resistance|code3";
    match code {
        "three_digit" => Some(format!("{{{three}}}")),
        "four_digit" => Some(format!(
            "{{field:Resistance|code4?field:Tolerance<=1%;{three}}}"
        )),
        "eia96" => Some(format!(
            "{{field:Resistance|eia96?field:Tolerance<=1%;{three}}}"
        )),
        _ => None,
    }
}

/// The resistor code rule: the `resistor_code` the parameters choose, or
/// by size (`auto`): none on 0402 and smaller, three digits up to 0603,
/// four digits at 1 % on larger chips.
fn resistor_marking(code: &str, length: i64) -> Option<String> {
    let code = match code {
        "auto" if length <= UNMARKED_MAX_LENGTH_NM => "none",
        "auto" if length <= THREE_DIGIT_MAX_LENGTH_NM => "three_digit",
        "auto" => "four_digit",
        other => other,
    };
    resistor_code_line(code)
}

/// The pin-1 dot of a polarised chip (an LED): a filled silkscreen circle
/// of this radius beyond pad 1's −x edge, clear of its mask opening by the
/// silkscreen clearance (as the host's template marked a polarised
/// two-terminal part).
const PIN_ONE_DOT_RADIUS_NM: i64 = 200_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Resistor,
    Capacitor,
    Inductor,
    Ferrite,
    Led,
}

impl Part {
    const ALL: [(Self, &'static str, &'static str); 5] = [
        (Self::Resistor, "resistor", "Resistor"),
        (Self::Capacitor, "capacitor", "Capacitor"),
        (Self::Inductor, "inductor", "Inductor"),
        (Self::Ferrite, "ferrite", "Ferrite bead"),
        (Self::Led, "led", "LED"),
    ];

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map(|(p, _, _)| *p)
    }

    /// The part in a name, e.g. "Chip resistor 1.60 × 0.80 mm".
    fn noun(self) -> &'static str {
        match self {
            Self::Resistor => "resistor",
            Self::Capacitor => "capacitor",
            Self::Inductor => "inductor",
            Self::Ferrite => "ferrite bead",
            Self::Led => "LED",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Resistor => "R",
            Self::Capacitor => "C",
            Self::Inductor => "L",
            Self::Ferrite => "FB",
            Self::Led => "D",
        }
    }
}

fn length(key: &str, label: &str, min_nm: i64, max_nm: i64, default: i64, group: &str) -> Param {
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

fn choices(pairs: &[(&str, &str)]) -> Vec<Choice> {
    pairs
        .iter()
        .map(|(key, label)| Choice {
            key: (*key).into(),
            label: (*label).into(),
        })
        .collect()
}

fn enumeration(
    key: &str,
    label: &str,
    options: &[(&str, &str)],
    default: &str,
    group: &str,
) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Enum {
            choices: choices(options),
        },
        default: ParamValue::Text(default.into()),
        group: Some(group.into()),
        context: None,
        ..Param::BLANK
    }
}

/// The full description. Unreadable presets are a build bug that the
/// golden and preset tests catch; describe still answers, without them.
pub(crate) fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The parameters a form shows in its advanced section: everything but
/// what a person chooses the part by.
const ADVANCED: &[&str] = &[
    "termination",
    "lands",
    "land_length",
    "land_width",
    "land_pitch",
    "land_gap_min",
    "resistor_style",
    "resistor_code",
];

/// The description, with `presets` (generate checks parameters against it
/// without reading the preset table, which costs most of describe's work).
fn description_with(presets: Vec<Preset>) -> Description {
    let mut parts: Vec<(&str, &str)> = Part::ALL.iter().map(|(_, k, l)| (*k, *l)).collect();
    parts.push(("zero_ohm", "0 Ω link"));
    let mut gap = length("land_gap_min", "Least land gap", 0, MM, 200_000, "lands")
        .visible_when_is("lands", &["estimated"]);
    gap.help =
        Some("The least gap between the two lands; the project's land rules fill it.".into());
    gap.context = Some("project.land.chip_gap_min".into());
    let mut style = enumeration(
        "resistor_style",
        "Resistor symbol",
        &[("iec", "IEC (rectangle)"), ("us", "US (zigzag)")],
        "iec",
        "symbol",
    )
    .visible_when_is("part", &["resistor", "zero_ohm"]);
    style.context = Some("project.symbols.resistor_style".into());
    let mut land_mode = enumeration(
        "lands",
        "Lands",
        &[
            ("estimated", "Estimated from the body"),
            ("explicit", "Given"),
        ],
        "estimated",
        "lands",
    );
    land_mode.help = Some("Given lands use land length, width and pitch as stated.".into());
    let when = |part: &str| {
        let mut m = v1::Params::new();
        m.insert("part".into(), ParamValue::Text(part.into()));
        m
    };
    let mut params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        enumeration("part", "Part", &parts, "resistor", "part"),
        length("length", "Body length", 200_000, 8 * MM, 1_600_000, "body"),
        length("width", "Body width", 100_000, 6 * MM, 800_000, "body"),
        length("height", "Body height", 50_000, 3 * MM, 450_000, "body"),
        length(
            "termination",
            "Termination length",
            50_000,
            2 * MM,
            300_000,
            "body",
        ),
        land_mode,
        length(
            "land_length",
            "Land length",
            50_000,
            5 * MM,
            900_000,
            "lands",
        )
        .visible_when_is("lands", &["explicit"]),
        length(
            "land_width",
            "Land width",
            50_000,
            6 * MM,
            1_000_000,
            "lands",
        )
        .visible_when_is("lands", &["explicit"]),
        length(
            "land_pitch",
            "Land pitch",
            100_000,
            10 * MM,
            1_300_000,
            "lands",
        )
        .visible_when_is("lands", &["explicit"]),
        gap,
        style,
    ];
    params.push(sparksmith_generator_sdk::marking::param());
    params.push(sparksmith_generator_sdk::marking::height_param());
    let mut code = enumeration(
        "resistor_code",
        "Resistor value code",
        &[
            ("auto", "By size"),
            ("none", "None"),
            ("three_digit", "Three digits"),
            ("four_digit", "Four digits at 1 %"),
            ("eia96", "EIA-96 at 1 %"),
        ],
        "auto",
        "marking",
    )
    .visible_when_is("part", &["resistor"]);
    code.help = Some(
        "The value code a resistor carries (IEC 60062): by size none on 0402 and smaller, three digits up to 0603, four digits at 1 % on larger chips; EIA-96 at 1 % where the maker marks so. Three digits where the chosen code cannot hold the value. Lines in Top marking replace it."
            .into(),
    );
    params.push(code);
    let rules = vec![
        Rule {
            text: "2 × termination < body length".into(),
            fields: vec!["termination".into(), "length".into()],
        },
        Rule {
            text: "Given lands: land length < land pitch, so the lands do not touch".into(),
            fields: vec!["lands".into(), "land_length".into(), "land_pitch".into()],
        },
    ];
    let offer = PartOffer {
        families: vec!["chip".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec!["{part} {size:code}".into(), "{value} {size:code}".into()],
            examples: vec!["resistor 0603".into(), "10k 0603".into(), "led 0805".into()],
        }],
        instance_fields: vec![
            InstanceField {
                standard_field: "value".into(),
                when: v1::Params::new(),
            },
            InstanceField {
                standard_field: "colour".into(),
                when: when("led"),
            },
        ],
    };
    ux::advanced(
        Description {
            abi: v1::ABI,
            id: "chip".into(),
            version: VERSION,
            title: "Chip passives and LEDs".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: v1::GENERATE_PART.into(),
                effect: Effect::None,
                title: Some("Make a chip part".into()),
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

/// A chip's dimensions, checked.
struct Dims {
    part: Part,
    length: i64,
    width: i64,
    height: i64,
    termination: i64,
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let part_key = args.text("part").map_err(one)?;
    let part = Part::from_key(if part_key == "zero_ohm" {
        "resistor"
    } else {
        part_key
    })
    .ok_or_else(|| {
        vec![problem(
            "param.out_of_range",
            "part",
            format!("Part \"{part_key}\" is not one this generator makes."),
        )]
    })?;
    let d = Dims {
        part,
        length: args.int("length").map_err(one)?,
        width: args.int("width").map_err(one)?,
        height: args.int("height").map_err(one)?,
        termination: args.int("termination").map_err(one)?,
    };
    if 2 * d.termination >= d.length {
        return Err(vec![problem(
            "param.inconsistent",
            "termination",
            format!(
                "The two terminations (2 × {}) are not shorter than the body ({}).",
                mm_text(d.termination),
                mm_text(d.length)
            ),
        )]);
    }
    Ok(d)
}

/// Land centre x (of the +x land) and size.
fn lands(args: &Args<'_>, d: &Dims) -> Result<(i64, [i64; 2], bool), Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let overflow = || {
        vec![problem(
            "param.out_of_range",
            "length",
            "The dimensions are too large to compute lands.".into(),
        )]
    };
    if args.text("lands").map_err(one)? == "explicit" {
        let size = [
            args.int("land_length").map_err(one)?,
            args.int("land_width").map_err(one)?,
        ];
        let pitch = args.int("land_pitch").map_err(one)?;
        if size[0] >= pitch {
            return Err(vec![problem(
                "param.inconsistent",
                "land_length",
                format!(
                    "Lands of {} at a pitch of {} would touch.",
                    mm_text(size[0]),
                    mm_text(pitch)
                ),
            )]);
        }
        let x = div_round(pitch, 2).ok_or_else(overflow)?;
        return Ok((x, size, false));
    }
    let gap = args.int("land_gap_min").map_err(one)?;
    // The size's recommended lands, or the estimate for a body that is
    // no listed size. The inner edges stay at least the least gap apart:
    // trim the heel, never the toe.
    let (outer, inner, width) = match size_lands_of(d.length, d.width) {
        Some(s) => (
            div_round(s.span, 2).ok_or_else(overflow)?,
            div_round(s.gap, 2).ok_or_else(overflow)?,
            s.land_width,
        ),
        None => estimated_edges(d).ok_or_else(overflow)?,
    };
    let inner = inner.max(div_round(gap, 2).ok_or_else(overflow)?);
    if inner >= outer {
        return Err(vec![problem(
            "param.inconsistent",
            "land_gap_min",
            format!(
                "A least land gap of {} leaves no land on a {} body.",
                mm_text(gap),
                mm_text(d.length)
            ),
        )]);
    }
    let size = [outer - inner, width];
    let centre = div_round(outer + inner, 2).ok_or_else(overflow)?;
    Ok((centre, size, true))
}

fn pad(key: &str, at: [i64; 2], size: [i64; 2]) -> Pad {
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

fn symbol(part: Part, resistor_style: &str) -> Symbol {
    let mut d = Drawing::default();
    let m = |v: i64| v * MM / 1000; // thousandths of a mm
    match part {
        Part::Resistor => {
            d.two_pins("1", "2", m(2500), m(2500));
            if resistor_style == "us" {
                let mut points = vec![[m(-2500), 0]];
                for k in 0..6i64 {
                    // x = −2.5 + 5 (2k + 1) / 12 mm
                    let x = m(-2500) + div_round(m(5000) * (2 * k + 1), 12).unwrap_or(0);
                    points.push([x, if k % 2 == 0 { m(1000) } else { m(-1000) }]);
                }
                points.push([m(2500), 0]);
                d.open(Primitive::Polyline { points });
            } else {
                d.shape(
                    Primitive::Rect {
                        min: [m(-2500), m(-1000)],
                        max: [m(2500), m(1000)],
                    },
                    draw::STROKE_NM,
                    Fill::Body,
                );
            }
            d.labels(m(1000), m(-1000));
        }
        Part::Capacitor => {
            d.two_pins("1", "2", m(500), m(500));
            d.plate([m(-500), m(-1750)], [m(-500), m(1750)]);
            d.plate([m(500), m(-1750)], [m(500), m(1750)]);
            d.labels(m(1750), m(-1750));
        }
        Part::Inductor => {
            d.two_pins("1", "2", m(2500), m(2500));
            for k in 0..4i64 {
                if let Some(arc) =
                    draw::arc([m(-1875) + k * m(1250), 0], m(625), 180 * DEG, -180 * DEG)
                {
                    d.open(arc);
                }
            }
            d.labels(m(625), m(-500));
        }
        Part::Ferrite => {
            d.two_pins("1", "2", m(2500), m(2500));
            d.line([m(-2500), 0], [m(2500), 0]);
            // A slanted solid block across the line.
            let corners = [[-600, -1600], [600, -1600], [600, 1600], [-600, 1600]];
            let points: Vec<[i64; 2]> = corners
                .iter()
                .filter_map(|[u, v]| draw::rotate_45([m(*u), m(*v)]))
                .collect();
            d.shape(Primitive::Polygon { points }, draw::STROKE_NM, Fill::Solid);
            d.labels(m(1600), m(-1600));
        }
        Part::Led => {
            // Anode (terminal 2) left, cathode (terminal 1) right.
            d.pin("2", [-draw::TWO_TERMINAL_PIN_X_NM, 0], RIGHT, m(3750));
            d.pin("1", [draw::TWO_TERMINAL_PIN_X_NM, 0], LEFT, m(3750));
            d.shape(
                Primitive::Polygon {
                    points: vec![[m(-1250), m(1250)], [m(-1250), m(-1250)], [m(1250), 0]],
                },
                draw::STROKE_NM,
                Fill::Body,
            );
            d.line([m(1250), m(-1250)], [m(1250), m(1250)]);
            // Two arrows leaving the junction, up and to the right.
            for dx in [-500, 500] {
                d.arrow([m(dx - 250), m(1250)], [m(dx + 750), m(2250)]);
            }
            d.labels(m(2500), m(-1250));
        }
    }
    Symbol {
        units: vec![d.unit("A")],
    }
}

/// Edge rounds (est.: tumbled ceramic chips and dipped terminations show
/// 20–80 µm radii), capped by the chip's size in [`model`].
const BODY_EDGE_NM: i64 = 60_000;
const END_EDGE_NM: i64 = 80_000;
/// The overcoat's thickness (est.: thick-film overcoats are 10–40 µm), at
/// most a tenth of the chip height.
const OVERCOAT_NM: i64 = 30_000;
/// The overcoat stops this far in from the long edges (docs/materials.md).
const OVERCOAT_INSET_NM: i64 = 40_000;
/// A chip LED's substrate thickness (Kingbright's APT1608 and APT2012
/// drawings both give 0.25 mm), at most half the height.
const LED_SUBSTRATE_NM: i64 = 250_000;
/// Round of the lens's top edges (est.), capped by the lens's size.
const LENS_EDGE_NM: i64 = 100_000;

/// `n / d` to the nearest nanometre (the divisors here are small and
/// positive, so it never fails).
fn part_of(n: i64, d: i64) -> i64 {
    div_round(n, d).unwrap_or(0)
}

/// The SHA-256 of each part file in the bundle (`parts/`), written by the
/// build script.
mod parts {
    include!(concat!(env!("OUT_DIR"), "/parts.rs"));
}

/// The chip's 3D model: the bundle's part file for the part (a ceramic or
/// ferrite body between two wrapped end terminations; on a thick-film
/// resistor a black overcoat raised on the alumina's top; on a chip LED a
/// thin white substrate and terminations under a clear lens), with every
/// parameter of the file given: the body, the termination length, and the
/// overcoat, substrate and edge rounds the part's size decides. Each
/// termination is centred on its lead's contact ((length − termination) / 2
/// from the middle), lead 1 (pin 1) at −x.
fn model(d: &Dims) -> v1::Model {
    let overcoat = part_of(d.height, 10).min(OVERCOAT_NM);
    let inset = OVERCOAT_INSET_NM.min(part_of(d.width, 4));
    let substrate = LED_SUBSTRATE_NM.min(part_of(d.height, 2));
    let (asset, resistor, led) = match d.part {
        Part::Resistor => (parts::CHIP_RESISTOR, true, false),
        Part::Capacitor => (parts::CHIP_CAPACITOR, false, false),
        Part::Inductor | Part::Ferrite => (parts::CHIP_FERRITE, false, false),
        Part::Led => (parts::CHIP_LED, false, true),
    };
    let mut values = v1::Params::new();
    let mut set = |name: &str, nm: i64| {
        values.insert(name.into(), ParamValue::Int(nm));
    };
    set("length", d.length);
    set("width", d.width);
    set("height", d.height);
    set("termination", d.termination);
    if resistor {
        set("overcoat", overcoat);
    }
    if led {
        set("substrate", substrate);
        let radius = LENS_EDGE_NM
            .min(part_of(part_of(d.width, 2), 2))
            .min(part_of(d.height - substrate, 2));
        set("lens_round", radius);
    }
    // The body's long edges stay below the overcoat's inset, so the
    // overcoat sits on the flat; an LED's terminations wrap its substrate.
    let end_top = if led { substrate } else { d.height };
    let small = d.width.min(end_top);
    let mut body_edge = BODY_EDGE_NM.min(part_of(small, 10));
    if resistor {
        body_edge = body_edge.min(inset);
    }
    set("body_round", body_edge);
    let end_edge = END_EDGE_NM
        .min(part_of(small * 3, 20))
        .min(part_of(d.termination, 3));
    set("end_round", end_edge);
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

fn terminals(part: Part) -> Vec<Terminal> {
    let names = if part == Part::Led {
        ["K", "A"]
    } else {
        ["1", "2"]
    };
    ["1", "2"]
        .iter()
        .zip(names)
        .map(|(key, name)| Terminal {
            key: (*key).into(),
            name: name.into(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        })
        .collect()
}

pub(crate) fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let zero_ohm = args.text("part").map_err(|p| vec![p])? == "zero_ohm";
    let (x, size, estimated) = lands(&args, &d)?;
    let pads = vec![pad("1", [-x, 0], size), pad("2", [x, 0], size)];
    let body = Box2::centred([0, 0], [d.length, d.width]);
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    if d.part == Part::Led
        && let Some(first) = pads.first()
    {
        let half = land::pad_box(first).size()[0] / 2;
        silk.push(Graphic {
            key: "pin1".into(),
            shape: Primitive::Circle {
                center: [
                    first.at[0]
                        - half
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
    let lead_x = div_round(d.length - d.termination, 2).unwrap_or(0);
    let package = Package {
        ports: Vec::new(),
        terminals: vec!["1".into(), "2".into()],
        geometry: PackageGeometry {
            envelope_nm: [d.length, d.width, d.height],
            max_envelope_nm: None,
            seating_nm: 0,
            leads: vec![
                Lead {
                    key: "1".into(),
                    contact: [-lead_x, 0, 0],
                },
                Lead {
                    key: "2".into(),
                    contact: [lead_x, 0, 0],
                },
            ],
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
    let mut notes: Vec<String> = Vec::new();
    if estimated {
        notes.push(
            "Lands are a chip manufacturer's recommended pattern for the body's size \
             (estimated from the body for other sizes); \
             confirm them against the part's recommended land pattern."
                .into(),
        );
    }
    let component_part = request.scope == Scope::Component;
    let name = format!(
        "Chip {} {} × {} mm",
        d.part.noun(),
        mm_text(d.length).trim_end_matches(" mm"),
        mm_text(d.width).trim_end_matches(" mm"),
    );
    let mut fields = vec![String::from("value")];
    if d.part == Part::Led {
        fields.push("colour".into());
    }
    let mut marking = sparksmith_generator_sdk::marking::of(&args, d.part == Part::Resistor)
        .map_err(|p| vec![p])?;
    if marking.is_none() {
        let text_height = sparksmith_generator_sdk::marking::height(&args).map_err(|p| vec![p])?;
        marking = match d.part {
            Part::Resistor => {
                resistor_marking(args.text("resistor_code").map_err(|p| vec![p])?, d.length).map(
                    |line| v1::Marking {
                        lines: vec![line],
                        ink: true,
                        text_height,
                        ..v1::Marking::default()
                    },
                )
            }
            Part::Led => Some(v1::Marking {
                colour: Some(CATHODE_MARK_COLOUR),
                polarity: Some(v1::Polarity {
                    mark: v1::PolarityShape::Bar,
                    at: v1::MarkPlace::Start,
                }),
                ..v1::Marking::default()
            }),
            _ => None,
        };
    }
    Ok(Generation {
        orderable: Vec::new(),
        marking: if zero_ohm { None } else { marking },
        component: component_part.then(|| Component {
            ties: zero_ohm
                .then(|| v1::Tie {
                    id: 1,
                    form: v1::TieForm::ZeroOhm,
                    ends: vec!["1".into(), "2".into()],
                })
                .into_iter()
                .collect(),
            assembly: Default::default(),
            terminals: terminals(d.part),
            prefix: d.part.prefix().into(),
            name: if zero_ohm { "0 Ω link".into() } else { name },
            fields,
        }),
        symbol: if component_part {
            Some(symbol(
                d.part,
                args.text("resistor_style").map_err(|p| vec![p])?,
            ))
        } else {
            None
        },
        package,
        footprint,
        binding: if component_part {
            ["1", "2"]
                .iter()
                .map(|k| BindingEntry {
                    package_terminal: (*k).into(),
                    terminal: (*k).into(),
                })
                .collect()
        } else {
            Vec::new()
        },
        model: Some(model(&d)),
        fields: Vec::new(),
        notes,
    })
}
