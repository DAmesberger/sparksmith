//! The no-lead generator: DFN/SON packages (terminals on the two long
//! sides) and QFN packages (on all four), with or without an exposed pad,
//! as a symbol, package, footprint and 3D model.
//!
//! Terminals are numbered counter-clockwise seen from above, from the −x
//! end of the −y row: the −y row in +x, then (four sides) the +x row in
//! +y, the +y row in −x and the −x row in −y. The exposed pad follows as
//! terminal `EP`.
//!
//! Lands are estimated (an original rule of thumb, not a land-pattern
//! standard), as the host's no-lead template did: each perimeter land is
//! 0.05 mm wider than its terminal, but never so wide that neighbours at
//! the pitch lose the least mask web (`mask_web` plus the inherited mask
//! opening on both sides), and never narrower than the terminal; it is the
//! terminal's length + 0.4 mm long, centred on the terminal. With an
//! exposed pad, every perimeter land's heel is pulled back so it keeps
//! `pad_clearance` from the pad (at most half the land). On four sides,
//! the end lands of two sides that meet at a corner give up the least heel
//! that leaves the same copper gap between them.
//!
//! The presets are the no-lead starter table, in nm: JEDEC MO-220 (QFN)
//! and MO-229 (DFN) body sizes, pitches and terminals, each with one
//! typical exposed pad size, as the table says.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, LEFT, RIGHT};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::units::{MM, UM, div_round};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Choice, Component, Description, Direction, Effect, Fill,
    Footprint, Generation, Grammar, Graphic, Lead, Opening, Package, PackageGeometry, Pad,
    PadShape, Param, ParamType, ParamValue, Params, PartOffer, Preset, Primitive, Problem, Request,
    Rule, Scope, Side, Symbol, SymbolPin, Terminal, VisibleWhen,
};
use sparksmith_generator_sdk::{Generator, export_generator};

/// The starter rows, in nm.
const PRESETS: &str = include_str!("../presets.json");

/// The generator's version (`Description::version`): 6 takes terminals
/// and lands given one by one (`terminal_numbers`, `given_land_numbers`;
/// the `sawn-terminals` part file); 8 gives the TI and Sensirion presets
/// their datasheets' pin tables (`pin_table`) and the TI and ADI presets
/// their ordering codes (`part_numbers`); 10 adds explicit land row / inner
/// / outer span parameters and maximum body dimensions for courtyard sizing;
/// 11 separates nominal `envelope_nm` from worst-case `max_envelope_nm`.
const VERSION: u32 = 11;

/// Most terminals on one side: the part files' looks are assigned up to
/// this count.
const MAX_PER_SIDE: i64 = 64;

/// A land is this much wider than its terminal…
const LAND_WIDTH_EXTRA_NM: i64 = 50_000;
/// …and this much longer.
const LAND_LENGTH_EXTRA_NM: i64 = 400_000;
/// Least copper-to-copper gap between adjacent perimeter lands when
/// `mask_web == 0` (fine-pitch gang-mask opening): 0.10 mm.
const MIN_GANG_COPPER_GAP_NM: i64 = 100_000;

/// The pin-1 dot: a filled silkscreen circle of this radius beyond pad 1's
/// −x edge, clear of its mask opening by the silkscreen clearance (as the
/// host's template marks pin 1 of a package of more than two terminals).
const PIN_ONE_DOT_RADIUS_NM: i64 = 200_000;

/// Leadframe thickness (est.: 0.2 mm is the common QFN frame), at most a
/// third of the body height.
const FRAME_NM: i64 = 200_000;
/// An LGA's lands: thin gold over nickel on its substrate (est.).
const LGA_LAND_NM: i64 = 50_000;
/// Round of the sawn body's top edges (est.: a saw-singulated moulding
/// keeps nearly sharp edges; a small round only catches the light), at
/// most a tenth of the body height.
const TOP_EDGE_NM: i64 = 30_000;
/// The pin-1 mark: a laser-marked dot (sawn packages are moulded as one
/// block, so they carry no moulded dimple; TI's RGV and DML outlines show
/// a pin-1 index area and Sensirion's SHT4x a dot), this deep, its radius
/// 6 % of the shorter body side within 0.1–0.25 mm, centred two radii in
/// from the −x, −y corner (est.).
const DOT_DEPTH_NM: i64 = 5_000;
const DOT_RADIUS_NM: [i64; 2] = [100_000, 250_000];

/// The pitch's range.
const PITCH_RANGE_NM: [i64; 2] = [100 * UM, 3 * MM];
/// The standard pitches a form offers at once: 0.4, 0.5, 0.65 and 0.8 mm.
const PITCHES_NM: [i64; 4] = [400_000, 500_000, 650_000, 800_000];
/// The terminal width's, body's and exposed pad's ranges.
const TERMINAL_WIDTH_RANGE_NM: [i64; 2] = [50 * UM, 2 * MM];
const BODY_RANGE_NM: [i64; 2] = [300 * UM, 30 * MM];
const PAD_RANGE_NM: [i64; 2] = [50 * UM, 30 * MM];
/// What the body edges follow: the rows (and the terminal width, length
/// and pull-back, which set the corner room).
const BODY_DRIVERS: [&str; 7] = [
    "sides",
    "terminals",
    "terminals_short",
    "pitch",
    "terminal_width",
    "terminal_length",
    "pullback",
];
/// What the exposed pad follows: the body inside the terminals and the
/// pad clearance.
const PAD_DRIVERS: [&str; 9] = [
    "sides",
    "terminals",
    "terminals_short",
    "pitch",
    "exposed_pad",
    "body_length",
    "body_width",
    "terminal_length",
    "pad_clearance",
];
/// A derived terminal width is at least this many eighths of the pitch to
/// stay (the presets give 3/8 to 5/8: 0.3 mm at 0.8, 0.25 at 0.5).
const TERMINAL_WIDTH_LEAST_EIGHTHS: i64 = 3;
/// A suggested terminal width is rounded down to 5 µm.
const TERMINAL_WIDTH_ROUND_NM: i64 = 5 * UM;
/// A suggested exposed pad leaves 0.1 mm more than twice the pad clearance
/// inside the terminals, rounded down to 0.05 mm (the QFN-16 3 × 3 mm
/// preset's 1.7 mm pad).
const PAD_MARGIN_NM: i64 = 100_000;
const PAD_ROUND_NM: i64 = 50_000;

pub struct NoLead;

export_generator!(NoLead);

fn length(key: &str, label: &str, range: [i64; 2], default: i64, group: &str) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Length {
            min_nm: range[0],
            max_nm: range[1],
            step_nm: None,
        },
        default: ParamValue::Int(default),
        group: Some(group.into()),
        ..Param::BLANK
    }
}

/// The largest given land size or offset, 10 mm.
const MAX_LAND_NM: i64 = 10_000_000;
/// The largest given land row / inner / outer span, 60 mm.
const MAX_SPAN_NM: i64 = 60_000_000;

/// A parameter of a given land pattern (0: estimated).
fn given(key: &str, label: &str, range: [i64; 2], help: &str) -> Param {
    let mut param = length(key, label, range, 0, "lands").advanced();
    param.help = Some(help.into());
    param
}

fn count(key: &str, label: &str, min: i64, default: i64) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Count {
            min,
            max: MAX_PER_SIDE,
            step: None,
        },
        default: ParamValue::Int(default),
        group: Some("terminals".into()),
        ..Param::BLANK
    }
}

/// The full description. Unreadable presets are a build bug that the
/// golden and preset tests catch; describe still answers, without them.
fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// The description, with `presets` (generate checks parameters against it
/// without reading the preset table).
fn description_with(presets: Vec<Preset>) -> Description {
    let mut web = length("mask_web", "Least mask web", [0, MM], 100_000, "lands").advanced();
    web.help = Some(
        "The least solder-mask web between two lands; the project's mask rules fill it.".into(),
    );
    web.context = Some("project.mask.web_min".into());
    let mut clearance = length(
        "pad_clearance",
        "Exposed pad clearance",
        [0, MM],
        200_000,
        "lands",
    )
    .advanced()
    .visible_when_flag("exposed_pad", true);
    clearance.help = Some(
        "The least gap between the exposed pad and a perimeter land; the project's land rules fill it."
            .into(),
    );
    clearance.context = Some("project.land.exposed_pad_clearance".into());
    let mut params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "sides".into(),
            label: "Terminal sides".into(),
            help: None,
            ty: ParamType::Enum {
                choices: vec![
                    Choice {
                        key: "two".into(),
                        label: "Two (DFN, SON)".into(),
                    },
                    Choice {
                        key: "four".into(),
                        label: "Four (QFN)".into(),
                    },
                ],
            },
            default: ParamValue::Text("four".into()),
            group: Some("terminals".into()),
            ..Param::BLANK
        },
        count("terminals", "Terminals per long side", 1, 4),
        count(
            "terminals_short",
            "Terminals per short side (0 on two sides)",
            0,
            4,
        )
        .visible_when_is("sides", &["four"])
        .derived_from(&["sides"]),
        length("pitch", "Pitch", PITCH_RANGE_NM, 500_000, "terminals")
            .quick_lengths_nm(&PITCHES_NM),
        length(
            "terminal_length",
            "Terminal length",
            [50 * UM, 3 * MM],
            400_000,
            "terminals",
        )
        .advanced(),
        length(
            "terminal_width",
            "Terminal width",
            TERMINAL_WIDTH_RANGE_NM,
            250_000,
            "terminals",
        )
        .advanced()
        .derived_from(&["pitch", "mask_web", "land_width"]),
        length("body_length", "Body length (x)", BODY_RANGE_NM, 3 * MM, "body")
            .advanced()
            .derived_from(&BODY_DRIVERS),
        length("body_width", "Body width (y)", BODY_RANGE_NM, 3 * MM, "body")
            .advanced()
            .derived_from(&BODY_DRIVERS),
        {
            let mut param = length(
                "body_length_max",
                "Maximum body length (x)",
                [0, BODY_RANGE_NM[1]],
                0,
                "body",
            )
            .advanced();
            param.help = Some(
                "Maximum body length (x) from the drawing's tolerance; 0 uses body_length. The courtyard encloses this."
                    .into(),
            );
            param
        },
        {
            let mut param = length(
                "body_width_max",
                "Maximum body width (y)",
                [0, BODY_RANGE_NM[1]],
                0,
                "body",
            )
            .advanced();
            param.help = Some(
                "Maximum body width (y) from the drawing's tolerance; 0 uses body_width. The courtyard encloses this."
                    .into(),
            );
            param
        },
        {
            let mut param = length(
                "body_height_max",
                "Maximum body height (z)",
                [0, 5 * MM],
                0,
                "body",
            )
            .advanced();
            param.help = Some(
                "Maximum overall seated body height (z) from the drawing's tolerance; 0 uses body_height. Preserved in the package's maximum clearance envelope."
                    .into(),
            );
            param
        },
        length(
            "body_height",
            "Body height",
            [100 * UM, 5 * MM],
            900_000,
            "body",
        )
        .advanced(),
        Param {
            key: "exposed_pad".into(),
            label: "Exposed pad".into(),
            help: None,
            ty: ParamType::Bool,
            default: ParamValue::Bool(true),
            group: Some("exposed pad".into()),
            ..Param::BLANK
        },
        length(
            "pad_length",
            "Exposed pad length (x)",
            PAD_RANGE_NM,
            1_700_000,
            "exposed pad",
        )
        .advanced()
        .visible_when_flag("exposed_pad", true)
        .derived_from(&PAD_DRIVERS),
        length(
            "pad_width",
            "Exposed pad width (y)",
            PAD_RANGE_NM,
            1_700_000,
            "exposed pad",
        )
        .advanced()
        .visible_when_flag("exposed_pad", true)
        .derived_from(&PAD_DRIVERS),
        Param {
            key: "thermal_via_count".into(),
            label: "Thermal via count".into(),
            help: Some("Number of thermal vias recommended in the exposed pad by the datasheet (0: none specified). Retained as layout guidance when vias are not emitted directly in the footprint.".into()),
            ty: ParamType::Count {
                min: 0,
                max: 64,
                step: None,
            },
            default: ParamValue::Int(0),
            group: Some("exposed pad".into()),
            ..Param::BLANK
        }
        .advanced()
        .visible_when_flag("exposed_pad", true),
        {
            let mut param = length(
                "thermal_via_drill",
                "Thermal via drill",
                [0, 2 * MM],
                0,
                "exposed pad",
            )
            .advanced()
            .visible_when_flag("exposed_pad", true);
            param.help = Some(
                "Recommended finished drill diameter for exposed-pad thermal vias (0: not specified)."
                    .into(),
            );
            param
        },
        {
            let mut param = length(
                "thermal_via_pitch",
                "Thermal via pitch",
                [0, 10 * MM],
                0,
                "exposed pad",
            )
            .advanced()
            .visible_when_flag("exposed_pad", true);
            param.help = Some(
                "Recommended centre-to-centre pitch of exposed-pad thermal vias (0: not specified)."
                    .into(),
            );
            param
        },
        web,
        clearance,
        given("land_width", "Land width", [0, MAX_LAND_NM], "The recommended land pattern's land width; 0 for the estimate from the terminal."),
        given("land_length", "Land length", [0, MAX_LAND_NM], "The recommended land pattern's land length; 0 for the estimate from the terminal."),
        given("land_offset", "Land offset outward", [-MAX_LAND_NM, MAX_LAND_NM], "How far each land's centre lies outward from its terminal's centre, every side alike; negative is inward. With a given width or length the lands are as given: no heel is trimmed for the exposed pad and no corner cleared."),
        given("land_row_span", "Land row centre span", [0, MAX_SPAN_NM], "Explicit centre-to-centre span between opposite land rows across y (and x on a square four-sided package); 0 uses land_offset or the estimate."),
        given("land_inner_span", "Land inner span", [0, MAX_SPAN_NM], "Explicit inner-to-inner land extent between opposite rows (e.g. a drawing's inner land span); 0 when not given."),
        given("land_outer_span", "Land outer span", [0, MAX_SPAN_NM], "Explicit outer-to-outer land extent between opposite rows (e.g. a drawing's outer land span); 0 when not given."),
        Param {
            key: "construction".into(),
            label: "Construction".into(),
            help: Some("Sawn moulding with copper bared at the cut (DFN, QFN); a land grid array of gold lands under a laminate substrate (LGA); or a sawn DFN with an opening in its top over the sensor (open-cavity sensors such as Sensirion's SHT4x).".into()),
            ty: ParamType::Enum {
                choices: vec![
                    Choice {
                        key: "sawn".into(),
                        label: "Sawn moulding".into(),
                    },
                    Choice {
                        key: "lga".into(),
                        label: "Land grid array".into(),
                    },
                    Choice {
                        key: "sensor_window".into(),
                        label: "Sensor opening in the top".into(),
                    },
                ],
            },
            default: ParamValue::Text("sawn".into()),
            group: Some("body".into()),
            ..Param::BLANK
        }
        .advanced(),
        Param {
            key: "wettable_flank".into(),
            label: "Wettable flanks".into(),
            help: Some("Sawn with an exposed pad: each terminal's outer end has a plated step solder wets, so the joint can be inspected from the side (automotive QFN and DFN).".into()),
            ty: ParamType::Bool,
            default: ParamValue::Bool(false),
            group: Some("terminals".into()),
            ..Param::BLANK
        }
        .advanced(),
        length(
            "pullback",
            "Terminal pull-back",
            [0, MM],
            0,
            "terminals",
        )
        .advanced(),
        length(
            "window_diameter",
            "Sensor opening diameter",
            [100 * UM, 5 * MM],
            600_000,
            "body",
        )
        .advanced()
        .visible_when_is("construction", &["sensor_window"]),
    ];
    params.extend(explicit_params());
    params.push(sparksmith_generator_sdk::marking::param());
    params.push(sparksmith_generator_sdk::marking::height_param());
    params.push(sparksmith_generator_sdk::marking::codes_param());
    params.push(sparksmith_generator_sdk::marking::pin1_dot_diameter_param());
    let rule = |text: &str, fields: &[&str]| Rule {
        text: text.into(),
        fields: fields.iter().map(|f| (*f).into()).collect(),
    };
    let rules = vec![
        rule(
            "Terminal width < pitch, so terminals do not touch",
            &["terminal_width", "pitch"],
        ),
        rule(
            "A side's terminals fit along its body edge",
            &[
                "terminals",
                "terminals_short",
                "pitch",
                "body_length",
                "body_width",
            ],
        ),
        rule(
            "2 × terminal length < body width (and length on four sides)",
            &["terminal_length", "body_width", "body_length"],
        ),
        rule(
            "The exposed pad lies inside the terminals",
            &["pad_length", "pad_width"],
        ),
    ];
    let offer = PartOffer {
        families: vec!["no_lead".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "qfn{count} {body_length:length}x{body_width:length}? {pitch:length}?".into(),
                "dfn{count} {body_length:length}x{body_width:length}? {pitch:length}?".into(),
            ],
            examples: vec!["QFN-16 3x3".into(), "DFN-8 2x2 0.5".into()],
        }],
        instance_fields: Vec::new(),
    };
    Description {
        abi: v1::ABI,
        id: "no-lead".into(),
        version: VERSION,
        title: "No-lead packages (DFN, QFN)".into(),
        licence: "MIT OR Apache-2.0".into(),
        deterministic: true,
        capabilities: vec![Capability {
            name: v1::GENERATE_PART.into(),
            effect: Effect::None,
            title: Some("Make a DFN or QFN part".into()),
            params,
            rules,
            presets,
            part: Some(offer),
        }],
        needs: Vec::new(),
    }
}

/// A list parameter in `group`.
fn list(key: &str, label: &str, help: &str, of: ParamType, max: usize, group: &str) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: Some(help.into()),
        ty: ParamType::List {
            of: alloc::boxed::Box::new(of),
            max_len: u32::try_from(max).unwrap_or(0),
        },
        default: ParamValue::List(Vec::new()),
        group: Some(group.into()),
        ..Param::BLANK
    }
    .advanced()
}

/// The parameters of terminals and lands given one by one.
fn explicit_params() -> Vec<Param> {
    let number = || ParamType::Text {
        max_chars: explicit::MAX_NUMBER_CHARS + 2,
    };
    let coord = || ParamType::Length {
        min_nm: -15 * MM,
        max_nm: 15 * MM,
        step_nm: None,
    };
    let size = || ParamType::Length {
        min_nm: 10 * UM,
        max_nm: 30 * MM,
        step_nm: None,
    };
    let slots = explicit::TERMINAL_SLOTS;
    let most = explicit::MAX_LANDS;
    let t = "terminals given one by one";
    let l = "lands given one by one";
    let params = vec![
        list(
            "terminal_numbers",
            "Number of each terminal rectangle",
            "Terminals given one by one, for packages no row pattern makes (L-shaped corner terminals, pins joined by lugs, pins at their own pitch): each entry is one rectangle of bared leadframe, and rectangles of one number are one terminal. When given, sides, counts, pitch, terminal sizes and the exposed pad are not used; the exposed pad is a terminal like any other.",
            number(),
            slots,
            t,
        ),
        list(
            "terminal_x",
            "Centre x of each terminal rectangle",
            "From the body centre.",
            coord(),
            slots,
            t,
        ),
        list(
            "terminal_y",
            "Centre y of each terminal rectangle",
            "From the body centre.",
            coord(),
            slots,
            t,
        ),
        list(
            "terminal_size_x",
            "Size x of each terminal rectangle",
            "Along x.",
            size(),
            slots,
            t,
        ),
        list(
            "terminal_size_y",
            "Size y of each terminal rectangle",
            "Along y.",
            size(),
            slots,
            t,
        ),
        list(
            "terminal_lift",
            "Lift of each terminal rectangle",
            "Its underside above the seating plane: 0 bares it underneath; more makes a half-etched neck the moulding covers, bared only at the sawn edge. Empty: all 0.",
            ParamType::Length {
                min_nm: 0,
                max_nm: MM,
                step_nm: None,
            },
            slots,
            t,
        ),
        list(
            "given_land_numbers",
            "Number of each given land",
            "The recommended land pattern, land by land; several lands may share a number. \"(N)\" lands terminal N without showing its number (a lug, a via in the exposed pad). Empty: each bared terminal rectangle grown 0.025 mm on every side.",
            number(),
            most,
            l,
        ),
        list(
            "given_land_x",
            "Centre x of each given land",
            "From the body centre.",
            coord(),
            most,
            l,
        ),
        list(
            "given_land_y",
            "Centre y of each given land",
            "From the body centre.",
            coord(),
            most,
            l,
        ),
        list(
            "given_land_size_x",
            "Size x of each given land",
            "Along x; a round land's diameter.",
            size(),
            most,
            l,
        ),
        list(
            "given_land_size_y",
            "Size y of each given land",
            "Along y.",
            size(),
            most,
            l,
        ),
        list(
            "given_land_shapes",
            "Shape of each given land",
            "Empty: all rectangles.",
            ParamType::Enum {
                choices: vec![
                    Choice {
                        key: "rect".into(),
                        label: "Rectangle".into(),
                    },
                    Choice {
                        key: "round".into(),
                        label: "Round".into(),
                    },
                ],
            },
            most,
            l,
        ),
        list(
            "given_land_drill",
            "Plated hole of each given land",
            "0 for a surface land; a round land with a plated hole (a via) otherwise. Empty: all 0.",
            ParamType::Length {
                min_nm: 0,
                max_nm: 5 * MM,
                step_nm: None,
            },
            most,
            l,
        ),
    ];
    // The rest of a package given one by one applies once its terminal
    // numbers are given.
    params
        .into_iter()
        .map(|p| {
            if p.key == "terminal_numbers" {
                p
            } else {
                p.visible_when(VisibleWhen::NotEquals {
                    param: "terminal_numbers".into(),
                    values: vec![ParamValue::List(Vec::new())],
                })
            }
        })
        .collect()
}

type Point2 = [i64; 2];

/// A no-lead package's values, checked.
struct Dims {
    four: bool,
    /// Terminals per long (±y) side and per short (±x) side (0 on two).
    n: i64,
    m: i64,
    pitch: i64,
    body: [i64; 3],
    /// Maximum body dimensions from tolerance (0: use nominal body).
    body_length_max: i64,
    body_width_max: i64,
    body_height_max: i64,
    terminal_length: i64,
    terminal_width: i64,
    pad: Option<Point2>,
    mask_web: i64,
    mask_expansion: i64,
    pad_clearance: i64,
    /// How far the terminals' outer ends lie in from the body edge.
    pullback: i64,
    construction: Construction,
    wettable: bool,
    window: i64,
    /// The recommended land pattern's land size, outward offset, and
    /// explicit row / inner / outer spans (0: estimated / unused).
    land_width: i64,
    land_length: i64,
    land_offset: i64,
    land_row_span: i64,
    land_inner_span: i64,
    land_outer_span: i64,
    /// Optional datasheet thermal-via layout guidance for the exposed pad (0: none).
    thermal_via_count: i64,
    thermal_via_drill: i64,
    thermal_via_pitch: i64,
    /// Optional explicit pin-1 dot diameter override (0: auto).
    pin1_dot_diameter: i64,
}

/// How the package is built (the part file it uses).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Construction {
    Sawn,
    Lga,
    SensorWindow,
}

impl Dims {
    /// Perimeter terminals.
    fn leads(&self) -> i64 {
        2 * (self.n + self.m)
    }

    fn body(&self) -> Box2 {
        Box2::centred([0, 0], [self.body[0], self.body[1]])
    }

    /// The maximum body box used to size the courtyard: never smaller than
    /// the nominal body, and encloses `body_length_max` / `body_width_max`
    /// when printed tolerances are supplied.
    fn courtyard_body(&self) -> Box2 {
        Box2::centred(
            [0, 0],
            [
                self.body[0].max(self.body_length_max),
                self.body[1].max(self.body_width_max),
            ],
        )
    }

    /// Perimeter land length: explicit `land_length`, else `(outer - inner) / 2`
    /// when both extents are given, else the terminal-based estimate.
    fn resolved_land_length(&self) -> i64 {
        if self.land_length > 0 {
            self.land_length
        } else if self.land_inner_span > 0 && self.land_outer_span > 0 {
            div_round(self.land_outer_span - self.land_inner_span, 2).unwrap_or(0)
        } else {
            self.terminal_length + LAND_LENGTH_EXTRA_NM
        }
    }

    /// Target centre-to-centre row span across y when explicitly given or
    /// derived from inner / outer land extents.
    fn explicit_row_span(&self) -> Option<i64> {
        if self.land_inner_span > 0 && self.land_outer_span > 0 {
            div_round(self.land_inner_span + self.land_outer_span, 2)
        } else if self.land_row_span > 0 {
            Some(self.land_row_span)
        } else if self.land_outer_span > 0 {
            Some(self.land_outer_span - self.resolved_land_length())
        } else if self.land_inner_span > 0 {
            Some(self.land_inner_span + self.resolved_land_length())
        } else {
            None
        }
    }

    /// Lead `k` (from 0) lies on a short (±x) side.
    fn across_x(&self, k: i64) -> bool {
        let (n, m) = (self.n, self.m);
        self.four && ((n..n + m).contains(&k) || (2 * n + m..2 * (n + m)).contains(&k))
    }

    /// Where each lead's terminal centre is, in lead order.
    fn lead_points(&self) -> Vec<Point2> {
        let tl = self.terminal_length;
        // Half the body less half the terminal, across y and across x.
        let reach = [
            div_round(self.body[1] - tl, 2).unwrap_or(0) - self.pullback,
            div_round(self.body[0] - tl, 2).unwrap_or(0) - self.pullback,
        ];
        let along = |i: i64, count: i64| centred(i, count, self.pitch);
        let (n, m) = (self.n, self.m);
        let mut out: Vec<Point2> = (0..n).map(|i| [along(i, n), -reach[0]]).collect();
        out.extend((0..m).map(|i| [reach[1], along(i, m)]));
        out.extend((0..n).rev().map(|i| [along(i, n), reach[0]]));
        out.extend((0..m).rev().map(|i| [-reach[1], along(i, m)]));
        out
    }

    /// The least copper gap between two lands: the mask web plus the
    /// captured mask expansion on both sides, or `MIN_GANG_COPPER_GAP_NM`
    /// when `mask_web == 0` (an intentional fine-pitch gang-mask opening).
    fn copper_gap(&self) -> i64 {
        if self.mask_web == 0 {
            MIN_GANG_COPPER_GAP_NM
        } else {
            (self.mask_web + 2 * self.mask_expansion).max(0)
        }
    }
}

/// `(i − (n − 1) / 2) × pitch`, to the nearest nanometre.
fn centred(i: i64, n: i64, pitch: i64) -> i64 {
    div_round((2 * i - (n - 1)) * pitch, 2).unwrap_or(0)
}

fn dims(args: &Args<'_>, estimate_lands: bool) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let four = args.text("sides").map_err(one)? == "four";
    let pad = if args.flag("exposed_pad").map_err(one)? {
        Some([
            args.int("pad_length").map_err(one)?,
            args.int("pad_width").map_err(one)?,
        ])
    } else {
        None
    };
    let d = Dims {
        four,
        n: args.int("terminals").map_err(one)?,
        m: args.int("terminals_short").map_err(one)?,
        pitch: args.int("pitch").map_err(one)?,
        body: [
            args.int("body_length").map_err(one)?,
            args.int("body_width").map_err(one)?,
            args.int("body_height").map_err(one)?,
        ],
        body_length_max: args.int("body_length_max").map_err(one)?,
        body_width_max: args.int("body_width_max").map_err(one)?,
        body_height_max: args.int("body_height_max").map_err(one)?,
        terminal_length: args.int("terminal_length").map_err(one)?,
        terminal_width: args.int("terminal_width").map_err(one)?,
        pad,
        mask_web: args.int("mask_web").map_err(one)?,
        mask_expansion: args.int(v1::BOARD_MASK_EXPANSION).map_err(one)?,
        pad_clearance: args.int("pad_clearance").map_err(one)?,
        pullback: args.int("pullback").map_err(one)?,
        construction: match args.text("construction").map_err(one)? {
            "lga" => Construction::Lga,
            "sensor_window" => Construction::SensorWindow,
            _ => Construction::Sawn,
        },
        wettable: args.flag("wettable_flank").map_err(one)?,
        window: args.int("window_diameter").map_err(one)?,
        land_width: args.int("land_width").map_err(one)?,
        land_length: args.int("land_length").map_err(one)?,
        land_offset: args.int("land_offset").map_err(one)?,
        land_row_span: args.int("land_row_span").map_err(one)?,
        land_inner_span: args.int("land_inner_span").map_err(one)?,
        land_outer_span: args.int("land_outer_span").map_err(one)?,
        thermal_via_count: args.int("thermal_via_count").map_err(one)?,
        thermal_via_drill: args.int("thermal_via_drill").map_err(one)?,
        thermal_via_pitch: args.int("thermal_via_pitch").map_err(one)?,
        pin1_dot_diameter: args
            .int(sparksmith_generator_sdk::marking::PIN1_DOT_DIAMETER_KEY)
            .map_err(one)?,
    };
    let mut problems = Vec::new();
    let mut rule = |ok: bool, field: &str, text: String| {
        if !ok {
            problems.push(problem("param.inconsistent", field, text));
        }
    };
    let [bl, bw, _] = d.body;
    let (tl, tw) = (d.terminal_length, d.terminal_width);
    // A row of `count` terminals at the pitch must fit along `edge`.
    let fits = |count: i64, edge: i64| (count - 1) * d.pitch + tw <= edge;
    rule(
        tw < d.pitch,
        "terminal_width",
        format!(
            "Terminals {} mm wide touch at a pitch of {} mm.",
            mm(tw),
            mm(d.pitch)
        ),
    );
    rule(
        fits(d.n, bl),
        "terminals",
        format!(
            "{} terminals at {} mm do not fit along the {} mm body length.",
            d.n,
            mm(d.pitch),
            mm(bl)
        ),
    );
    rule(
        2 * tl < bw,
        "terminal_length",
        format!(
            "Opposite terminals {} mm long meet across the {} mm body width.",
            mm(tl),
            mm(bw)
        ),
    );
    let inner = if four {
        rule(
            d.m >= 1,
            "terminals_short",
            "A four-sided package needs a terminal on each short side.".into(),
        );
        rule(
            fits(d.m, bw),
            "terminals_short",
            format!(
                "{} terminals at {} mm do not fit along the {} mm body width.",
                d.m,
                mm(d.pitch),
                mm(bw)
            ),
        );
        rule(
            2 * tl < bl,
            "terminal_length",
            format!(
                "Opposite terminals {} mm long meet across the {} mm body length.",
                mm(tl),
                mm(bl)
            ),
        );
        [bl - 2 * tl, bw - 2 * tl]
    } else {
        rule(
            d.m == 0,
            "terminals_short",
            "A two-sided package has no short-side terminals (0).".into(),
        );
        [bl, bw - 2 * tl]
    };
    rule(
        2 * (tl + d.pullback) < bw.min(if four { bl } else { bw }),
        "pullback",
        format!(
            "Terminals {} mm long pulled back {} mm meet across the body.",
            mm(tl),
            mm(d.pullback)
        ),
    );
    match d.construction {
        Construction::Sawn => rule(
            !d.wettable || d.pad.is_some(),
            "wettable_flank",
            "Wettable flanks are made for packages with an exposed pad.".into(),
        ),
        Construction::Lga => rule(
            four && d.pad.is_none() && !d.wettable && 4 * LGA_LAND_NM < d.body[2],
            "construction",
            "An LGA has lands on four sides, no exposed pad or wettable flanks, and a body over 0.2 mm tall.".into(),
        ),
        Construction::SensorWindow => rule(
            !four && d.pad.is_none() && !d.wettable && 2 * d.window < bl.min(bw),
            "construction",
            "A sensor opening is made in a two-sided package without an exposed pad or wettable flanks, its diameter under half the body.".into(),
        ),
    }
    if let Some([pl, pw]) = d.pad {
        rule(
            pl < inner[0] && pw < inner[1],
            "pad_length",
            format!(
                "A {} × {} mm exposed pad does not fit inside the terminals ({} × {} mm).",
                mm(pl),
                mm(pw),
                mm(inner[0]),
                mm(inner[1])
            ),
        );
    }
    if d.land_width > 0 && (d.n > 1 || d.m > 1) {
        rule(
            d.land_width < d.pitch,
            "land_width",
            format!(
                "Lands {} mm wide touch at a pitch of {} mm.",
                mm(d.land_width),
                mm(d.pitch)
            ),
        );
    }
    if estimate_lands && d.land_width == 0 && tw < d.pitch && (d.n > 1 || d.m > 1) {
        if d.mask_web == 0 {
            rule(
                tw + d.copper_gap() <= d.pitch,
                "terminal_width",
                format!(
                    "At {} mm pitch a {} mm terminal leaves less than {} mm copper gap between lands under a gang mask. Give a verified land width or adjust terminal width.",
                    mm(d.pitch),
                    mm(tw),
                    mm(MIN_GANG_COPPER_GAP_NM)
                ),
            );
        } else {
            rule(
                tw + d.copper_gap() <= d.pitch,
                "mask_web",
                format!(
                    "At {} mm pitch a {} mm terminal cannot keep a {} mm mask web with {} mm mask expansion per side. Give a verified land width or choose compatible mask rules.",
                    mm(d.pitch),
                    mm(tw),
                    mm(d.mask_web),
                    mm(d.mask_expansion)
                ),
            );
        }
    }
    rule(
        d.body_length_max == 0 || d.body_length_max >= bl,
        "body_length_max",
        format!(
            "Maximum body length {} mm is shorter than body length {} mm.",
            mm(d.body_length_max),
            mm(bl)
        ),
    );
    rule(
        d.body_width_max == 0 || d.body_width_max >= bw,
        "body_width_max",
        format!(
            "Maximum body width {} mm is shorter than body width {} mm.",
            mm(d.body_width_max),
            mm(bw)
        ),
    );
    rule(
        d.body_height_max == 0 || d.body_height_max >= d.body[2],
        "body_height_max",
        format!(
            "Maximum body height {} mm is shorter than body height {} mm.",
            mm(d.body_height_max),
            mm(d.body[2])
        ),
    );
    let has_explicit_span = d.land_row_span > 0 || d.land_inner_span > 0 || d.land_outer_span > 0;
    rule(
        !(has_explicit_span && d.land_offset != 0),
        "land_offset",
        "Give either land_offset or explicit land row/inner/outer span, not both.".into(),
    );
    if d.land_inner_span > 0 && d.land_outer_span > 0 {
        rule(
            d.land_outer_span > d.land_inner_span,
            "land_outer_span",
            format!(
                "Land outer span {} mm must exceed land inner span {} mm.",
                mm(d.land_outer_span),
                mm(d.land_inner_span)
            ),
        );
        let center = div_round(d.land_inner_span + d.land_outer_span, 2).unwrap_or(0);
        if d.land_row_span > 0 {
            rule(
                (d.land_row_span - center).abs() <= UM,
                "land_row_span",
                format!(
                    "Land row span {} mm disagrees with ({} + {}) / 2 = {} mm.",
                    mm(d.land_row_span),
                    mm(d.land_outer_span),
                    mm(d.land_inner_span),
                    mm(center)
                ),
            );
        }
    } else if d.land_outer_span > 0 {
        let len = d.resolved_land_length();
        rule(
            d.land_outer_span > len,
            "land_outer_span",
            format!(
                "Land outer span {} mm must exceed land length {} mm.",
                mm(d.land_outer_span),
                mm(len)
            ),
        );
        if d.land_row_span > 0 {
            let derived = d.land_outer_span - len;
            rule(
                (d.land_row_span - derived).abs() <= UM,
                "land_row_span",
                format!(
                    "Land row span {} mm disagrees with outer span {} mm minus land length {} mm ({} mm).",
                    mm(d.land_row_span),
                    mm(d.land_outer_span),
                    mm(len),
                    mm(derived)
                ),
            );
        }
    } else if d.land_inner_span > 0 && d.land_row_span > 0 {
        let len = d.resolved_land_length();
        let derived = d.land_inner_span + len;
        rule(
            (d.land_row_span - derived).abs() <= UM,
            "land_row_span",
            format!(
                "Land row span {} mm disagrees with inner span {} mm plus land length {} mm ({} mm).",
                mm(d.land_row_span),
                mm(d.land_inner_span),
                mm(len),
                mm(derived)
            ),
        );
    }
    let has_thermal_via_guidance =
        d.thermal_via_count > 0 || d.thermal_via_drill > 0 || d.thermal_via_pitch > 0;
    rule(
        !has_thermal_via_guidance || d.pad.is_some(),
        "thermal_via_count",
        "Thermal via guidance requires an exposed pad.".into(),
    );
    rule(
        d.thermal_via_drill == 0
            || d.thermal_via_pitch == 0
            || d.thermal_via_drill < d.thermal_via_pitch,
        "thermal_via_drill",
        format!(
            "Thermal via drill {} mm must be smaller than thermal via pitch {} mm.",
            mm(d.thermal_via_drill),
            mm(d.thermal_via_pitch)
        ),
    );
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

/// A length in mm as people write it: at least one decimal, at most as
/// many as it needs (0.5, 3.0, 1.65).
fn mm(nm: i64) -> String {
    let sign = if nm < 0 { "-" } else { "" };
    let nm = nm.abs();
    let whole = nm / MM;
    let mut frac = format!("{:06}", nm % MM);
    while frac.len() > 1 && frac.ends_with('0') {
        frac.pop();
    }
    format!("{sign}{whole}.{frac}")
}

/// A length in mm without a trailing `.0` (3, 0.5, 1.65), for names.
fn short_mm(nm: i64) -> String {
    let text = mm(nm);
    match text.strip_suffix(".0") {
        Some(whole) => whole.to_string(),
        None => text,
    }
}

/// The axis a perimeter land runs along: its long one.
fn long_axis(size: Point2) -> usize {
    usize::from(size[1] > size[0])
}

/// Shorten a rectangular land by `2 × half` nm at its heel (towards the
/// centre along `axis`), keeping its outer end in place: the half step is
/// rounded to whole nanometres once, so the trim is even.
fn shorten(pad: &mut Pad, axis: usize, half: i64) {
    let PadShape::Rect { size } = &mut pad.shape else {
        return;
    };
    size[axis] -= 2 * half;
    if pad.at[axis] < 0 {
        pad.at[axis] -= half;
    } else {
        pad.at[axis] += half;
    }
}

/// A rectangle in picometres: `[min x, min y, max x, max y]`.
type Pm = [i128; 4];

/// The copper box of a rectangular pad in picometres.
fn box_pm(pad: &Pad) -> Option<Pm> {
    let PadShape::Rect { size } = pad.shape else {
        return None;
    };
    // 2 × centre ± size in half-nanometres, then × 500 in picometres.
    let lo = |a: usize| i128::from(2 * pad.at[a] - size[a]) * 500;
    let hi = |a: usize| i128::from(2 * pad.at[a] + size[a]) * 500;
    Some([lo(0), lo(1), hi(0), hi(1)])
}

/// The squared distance between two rectangles (0 when they touch).
fn gap_squared(a: &Pm, b: &Pm) -> i128 {
    let dx = (a[0] - b[2]).max(b[0] - a[2]).max(0);
    let dy = (a[1] - b[3]).max(b[1] - a[3]).max(0);
    dx * dx + dy * dy
}

/// The estimated lands, in lead order, then the exposed pad.
fn pads(d: &Dims) -> Vec<Pad> {
    let gap = d.copper_gap();
    let explicit_span = d.explicit_row_span();
    let given = d.land_width > 0 || d.land_length > 0 || explicit_span.is_some();
    let width = if d.land_width > 0 {
        d.land_width
    } else {
        (d.terminal_width + LAND_WIDTH_EXTRA_NM)
            .min(d.pitch - gap)
            .max(d.terminal_width)
    };
    let land_length = d.resolved_land_length();
    let default_reach_y = div_round(d.body[1] - d.terminal_length, 2).unwrap_or(0) - d.pullback;
    let mut pads: Vec<Pad> = d
        .lead_points()
        .into_iter()
        .enumerate()
        .map(|(k, terminal)| {
            let k = i64::try_from(k).unwrap_or(0);
            // Outward from the body, across the land's side.
            let at = if let Some(row_span) = explicit_span {
                let half = div_round(row_span, 2).unwrap_or(0);
                if d.across_x(k) {
                    if d.body[0] == d.body[1] {
                        [terminal[0].signum() * half, terminal[1]]
                    } else {
                        let offset = half - default_reach_y;
                        [terminal[0] + terminal[0].signum() * offset, terminal[1]]
                    }
                } else {
                    [terminal[0], terminal[1].signum() * half]
                }
            } else if d.across_x(k) {
                [
                    terminal[0] + terminal[0].signum() * d.land_offset,
                    terminal[1],
                ]
            } else {
                [
                    terminal[0],
                    terminal[1] + terminal[1].signum() * d.land_offset,
                ]
            };
            let size = if d.across_x(k) {
                [land_length, width]
            } else {
                [width, land_length]
            };
            land(&(k + 1).to_string(), at, size)
        })
        .collect();
    let leads = pads.len();
    if let Some(pad) = d.pad {
        pads.push(land("EP", [0, 0], pad));
        if !given {
            trim_heels(&mut pads[..leads], d, pad, land_length);
        }
    }
    if d.four && !given {
        clear_corners(&mut pads[..leads], gap);
    }
    pads
}

fn land(key: &str, at: Point2, size: Point2) -> Pad {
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

/// Pull back every perimeter land's heel so it keeps the exposed pad
/// clearance from `pad`, by at most half its estimated length.
fn trim_heels(lands: &mut [Pad], d: &Dims, pad: Point2, land_length: i64) {
    // Twice the gap between a land's heel and the pad, across y (and x).
    let gap = |body: i64, pad: i64| body - d.terminal_length - land_length - pad;
    let mut worst = gap(d.body[1], pad[1]);
    if d.four {
        worst = worst.min(gap(d.body[0], pad[0]));
    }
    let trim = (2 * d.pad_clearance - worst).min(land_length);
    if trim <= 0 {
        return;
    }
    for p in lands {
        let PadShape::Rect { size } = p.shape else {
            continue;
        };
        let axis = long_axis(size);
        if 2 * size[axis] <= trim {
            continue;
        }
        // `trim` is twice the trim; half of the trim, rounded.
        shorten(p, axis, div_round(trim, 4).unwrap_or(0));
    }
}

/// Pull back the heels of the lands that meet at a corner of a four-sided
/// package, so their copper keeps `gap` apart: both lands of a pair give
/// up the same length, the least that does it; a pair that cannot be
/// cleared within half of the shorter land is left as it is.
fn clear_corners(lands: &mut [Pad], gap: i64) {
    let g = i128::from(gap) * 1000;
    let g2 = g * g;
    let info: Vec<(usize, Pm, i128)> = lands
        .iter()
        .filter_map(|p| {
            let PadShape::Rect { size } = p.shape else {
                return None;
            };
            let axis = long_axis(size);
            let outward = if p.at[axis] < 0 { -1 } else { 1 };
            Some((axis, box_pm(p)?, outward))
        })
        .collect();
    if info.len() != lands.len() {
        return;
    }
    // The box with its heel pulled back by `by` pm.
    let pulled = |(axis, b, outward): &(usize, Pm, i128), by: i128| {
        let mut b = *b;
        if *outward > 0 {
            b[*axis] += by;
        } else {
            b[*axis + 2] -= by;
        }
        b
    };
    let mut pull = vec![0_i128; lands.len()];
    for (i, a) in info.iter().enumerate() {
        for (j, b) in info.iter().enumerate().skip(i + 1) {
            if a.0 == b.0 || gap_squared(&a.1, &b.1) >= g2 {
                continue;
            }
            let length = |l: &(usize, Pm, i128)| l.1[l.0 + 2] - l.1[l.0];
            let most = length(a).min(length(b)) / 2;
            let clear = |by: i128| gap_squared(&pulled(a, by), &pulled(b, by)) >= g2;
            if !clear(most) {
                continue;
            }
            // The least whole picometre that clears.
            let (mut lo, mut hi) = (0_i128, most);
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if clear(mid) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            if let Some(p) = pull.get_mut(i) {
                *p = (*p).max(hi);
            }
            if let Some(p) = pull.get_mut(j) {
                *p = (*p).max(hi);
            }
        }
    }
    for ((p, (axis, _, _)), by) in lands.iter_mut().zip(&info).zip(pull) {
        if by > 0 {
            // Half the trim, rounded to whole nanometres.
            let half = div_round(i64::try_from(by).unwrap_or(0), 2000).unwrap_or(0);
            shorten(p, *axis, half);
        }
    }
}

/// A rectangle with the first half of the terminals down its left side and
/// the rest up its right side, on the symbol grid, the designator above
/// and the name below (the host's block symbol): every pin one module long.
fn symbol(keys: &[String]) -> Symbol {
    let step = draw::MODULE_NM;
    let count = i64::try_from(keys.len()).unwrap_or(0);
    let left = (count + 1) / 2;
    let rows = left.max(1);
    let top = (rows - 1) / 2 * step;
    let mut d = Drawing::default();
    d.shape(
        Primitive::Rect {
            min: [-2 * step, top - rows * step],
            max: [2 * step, top + step],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    d.labels(top + step, top - rows * step);
    for (k, key) in keys.iter().enumerate() {
        let k = i64::try_from(k).unwrap_or(0);
        let (at, rot) = if k < left {
            ([-3 * step, top - k * step], RIGHT)
        } else {
            ([3 * step, top - (count - 1 - k) * step], LEFT)
        };
        d.pins.push(SymbolPin {
            terminal: key.clone(),
            at,
            length_nm: step,
            rot_mdeg: rot,
            show_name: true,
            show_number: true,
        });
    }
    Symbol {
        units: vec![d.unit("A")],
    }
}

/// The pin-1 dot's radius on a body whose shorter side is `short`.
fn dot_radius(short: i64) -> i64 {
    let (lo, hi) = (DOT_RADIUS_NM[0], DOT_RADIUS_NM[1]);
    let radius = div_round(short * 6, 100).unwrap_or(lo).clamp(lo, hi);
    // On a body too small for it, the dot shrinks to fit.
    if 6 * radius >= short {
        div_round(short, 8).unwrap_or(0)
    } else {
        radius
    }
}

/// The pin-1 dot's radius, honouring an explicit `pin1_dot_diameter` override
/// (> 0) clamped to fit cleanly inside the body (`short / 6`).
fn dot_radius_for(short: i64, diameter_override: i64) -> i64 {
    if diameter_override > 0 {
        let max_r = div_round(short, 6).unwrap_or(0).max(1);
        div_round(diameter_override, 2)
            .unwrap_or(1)
            .clamp(1, max_r)
    } else {
        dot_radius(short)
    }
}

/// The leadframe (or an LGA's land) thickness under a body `height` tall.
fn frame_of(height: i64, lga: bool) -> i64 {
    let frame = if lga { LGA_LAND_NM } else { FRAME_NM };
    frame.min(div_round(height, 3).unwrap_or(0))
}

/// The top edges' round on a body `height` tall.
fn edge_round(height: i64) -> i64 {
    TOP_EDGE_NM.min(div_round(height, 10).unwrap_or(0))
}

/// The SHA-256 of each part file in the bundle (`parts/`), written by the
/// build script.
mod parts {
    include!(concat!(env!("OUT_DIR"), "/parts.rs"));
}

/// The package's 3D model: one of the bundle's four part files (two or
/// four sides, with or without an exposed pad), every parameter given. A
/// moulded body on the seating plane holds the leadframe's terminals flush
/// with its underside and side faces, one body pattern per side whose
/// count is a parameter, and the exposed pad; the body is cut round them,
/// so terminals and moulding stay disjoint. Its top edges are rounded, and
/// a dimple marks the pin-1 corner.
fn model(d: &Dims) -> v1::Model {
    let [bl, bw, bh] = d.body;
    let radius = dot_radius_for(bl.min(bw), d.pin1_dot_diameter);
    let mut values = v1::Params::new();
    let mut set = |name: &str, v: i64| {
        values.insert(name.into(), ParamValue::Int(v));
    };
    set("terminals", d.n);
    if d.four {
        set("terminals_short", d.m);
    }
    set("pitch", d.pitch);
    set("body_length", bl);
    set("body_width", bw);
    set("body_height", bh);
    set("terminal_length", d.terminal_length);
    set("terminal_width", d.terminal_width);
    set("pullback", d.pullback);
    set("frame", frame_of(bh, d.construction == Construction::Lga));
    set("edge_round", edge_round(bh));
    set("mark_radius", radius);
    set("mark_depth", DOT_DEPTH_NM);
    if let Some([pl, pw]) = d.pad {
        set("pad_length", pl);
        set("pad_width", pw);
    }
    if d.construction == Construction::SensorWindow {
        set("window_diameter", d.window);
    }
    let asset = match (d.construction, d.four, d.pad.is_some(), d.wettable) {
        (Construction::Lga, ..) => parts::LGA,
        (Construction::SensorWindow, ..) => parts::DFN_WINDOW,
        (_, false, false, _) => parts::DFN,
        (_, false, true, false) => parts::DFN_EP,
        (_, false, true, true) => parts::DFN_EP_WETTABLE,
        (_, true, false, _) => parts::QFN,
        (_, true, true, false) => parts::QFN_EP,
        (_, true, true, true) => parts::QFN_EP_WETTABLE,
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// The top marking the parameters ask for, laser-etched, with the preset's
/// code table (`marking_codes`) for a line's `{code}`.
pub(crate) fn marking(args: &Args<'_>) -> Result<Option<v1::Marking>, Problem> {
    let codes = sparksmith_generator_sdk::marking::codes(args)?;
    Ok(sparksmith_generator_sdk::marking::of(args, false)?.map(|m| v1::Marking { codes, ..m }))
}
fn generate(request: &Request, estimate_lands: bool) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    if explicit::given(&args)? {
        return explicit::generate(request, &args);
    }
    let d = dims(&args, estimate_lands)?;
    let pads = pads(&d);
    if let Some(target_span) = d.explicit_row_span() {
        let lead_count = usize::try_from(d.leads()).unwrap_or(0);
        for (k, pad) in pads.iter().take(lead_count).enumerate() {
            let k = i64::try_from(k).unwrap_or(0);
            let actual_span = if d.across_x(k) {
                if d.body[0] == d.body[1] {
                    Some(2 * pad.at[0].abs())
                } else {
                    None
                }
            } else {
                Some(2 * pad.at[1].abs())
            };
            if let Some(actual_span) = actual_span
                && (actual_span - target_span).abs() > 1
            {
                return Err(vec![problem(
                    "land.row_span_mismatch",
                    "land_row_span",
                    format!(
                        "Pad {} landed at row span {} mm, expected {} mm.",
                        pad.key,
                        mm(actual_span),
                        mm(target_span)
                    ),
                )]);
            }
        }
    }
    let body = d.body();
    let courtyard = land::courtyard(&pads, Some(d.courtyard_body())).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, d.mask_expansion);
    silk.push(land::silk_designator(body, top));
    let silk_dot_r =
        sparksmith_generator_sdk::marking::pin1_dot_radius(&args, PIN_ONE_DOT_RADIUS_NM)
            .map_err(|p| vec![p])?;
    if pads.len() > 2
        && let Some(first) = pads.first()
    {
        let width = land::pad_box(first).size()[0];
        silk.push(Graphic {
            key: "pin1".into(),
            shape: Primitive::Circle {
                center: [
                    first.at[0]
                        - div_round(width, 2).unwrap_or(0)
                        - d.mask_expansion.max(0)
                        - land::SILK_PAD_CLEARANCE_NM
                        - 2 * silk_dot_r,
                    first.at[1],
                ],
                radius_nm: silk_dot_r,
            },
            stroke_nm: 0,
            fill: Fill::Solid,
        });
    }
    let keys: Vec<String> = pads.iter().map(|p| p.key.clone()).collect();
    let nominal_envelope = [d.body[0], d.body[1], d.body[2]];
    let max_envelope = [
        d.body[0].max(d.body_length_max),
        d.body[1].max(d.body_width_max),
        d.body[2].max(d.body_height_max),
    ];
    let package = Package {
        ports: Vec::new(),
        terminals: keys.clone(),
        geometry: PackageGeometry {
            envelope_nm: nominal_envelope,
            max_envelope_nm: (max_envelope != nominal_envelope).then_some(max_envelope),
            seating_nm: 0,
            // Each terminal's centre (its land's heel may be trimmed), and
            // the exposed pad's.
            leads: keys
                .iter()
                .zip(d.lead_points().into_iter().chain(d.pad.map(|_| [0, 0])))
                .map(|(key, at)| Lead {
                    key: key.clone(),
                    contact: [at[0], at[1], 0],
                })
                .collect(),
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
    let family = if d.four { "QFN" } else { "DFN" };
    let pad = d.pad.map_or(String::new(), |[pl, pw]| {
        if pl == pw {
            format!(" EP {}", short_mm(pl))
        } else {
            format!(" EP {}×{}", short_mm(pl), short_mm(pw))
        }
    });
    let name = format!(
        "{family}-{} {}×{} {}{pad}",
        d.leads(),
        short_mm(d.body[0]),
        short_mm(d.body[1]),
        short_mm(d.pitch)
    );
    Ok(Generation {
        orderable: Vec::new(),
        marking: marking(&args).map_err(|p| vec![p])?,
        component: component_part.then(|| Component {
            ties: Default::default(),
            assembly: Default::default(),
            terminals: keys
                .iter()
                .map(|key| Terminal {
                    key: key.clone(),
                    name: key.clone(),
                    direction: Direction::Passive,
                    alternates: Vec::new(),
                    drive: None,
                    unconnected: None,
                })
                .collect(),
            prefix: "U".into(),
            name,
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(&keys)),
        package,
        footprint,
        binding: if component_part {
            keys.iter()
                .map(|k| BindingEntry {
                    package_terminal: k.clone(),
                    terminal: k.clone(),
                })
                .collect()
        } else {
            Vec::new()
        },
        model: Some(model(&d)),
        fields: Vec::new(),
        notes: {
            let mut notes = vec![if d.land_inner_span > 0 && d.land_outer_span > 0 {
                let span = d.explicit_row_span().unwrap_or(0);
                format!(
                    "Lands use the derived row span ({} + {}) / 2 = {} mm; confirm them, and the \
                     exposed pad, against the device's recommended land pattern.",
                    mm(d.land_outer_span),
                    mm(d.land_inner_span),
                    mm(span)
                )
            } else if d.land_width > 0
                || d.land_length > 0
                || d.land_offset != 0
                || d.explicit_row_span().is_some()
            {
                "Lands are the given land size and offset; confirm them, and the exposed pad, \
             against the device's recommended land pattern."
                    .into()
            } else {
                "Lands are estimated from the terminals; confirm them, and the exposed pad, against \
             the device's recommended land pattern."
                    .into()
            }];
            if d.thermal_via_count > 0 || d.thermal_via_drill > 0 || d.thermal_via_pitch > 0 {
                let mut details = Vec::new();
                if d.thermal_via_drill > 0 {
                    details.push(format!("drill {} mm", mm(d.thermal_via_drill)));
                }
                if d.thermal_via_pitch > 0 {
                    details.push(format!("pitch {} mm", mm(d.thermal_via_pitch)));
                }
                let detail_text = if details.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", details.join(", "))
                };
                let count_text = if d.thermal_via_count > 0 {
                    format!("{} thermal via(s)", d.thermal_via_count)
                } else {
                    "thermal vias".into()
                };
                notes.push(format!(
                    "Layout guidance (review required): datasheet specifies {count_text} in the \
                     exposed pad{detail_text} not emitted directly in the footprint; place \
                     thermal vias on the PCB per datasheet."
                ));
            }
            notes
        },
    })
}

/// `value` rounded up to a multiple of `step` (`step` > 0, `value` ≥ 0).
fn ceil_to(value: i64, step: i64) -> i64 {
    if step <= 0 {
        return value;
    }
    value
        .max(0)
        .saturating_add(step - 1)
        .checked_div(step)
        .unwrap_or(0)
        .saturating_mul(step)
}

/// `value` rounded down to a multiple of `step` (`step` > 0, `value` ≥ 0).
fn floor_to(value: i64, step: i64) -> i64 {
    value
        .max(0)
        .checked_div(step)
        .unwrap_or(0)
        .saturating_mul(step)
}

/// `current` when it lies in `[low, high]`, else `nominal`: a derived value
/// keeps what the person (or the preset) chose while it still suits the
/// drivers, so only a change that needs it moves it.
fn keep_or(current: Option<i64>, low: i64, high: i64, nominal: i64) -> i64 {
    match current {
        Some(v) if (low..=high).contains(&v) => v,
        _ => nominal,
    }
}

fn put(out: &mut Params, key: &str, value: i64) {
    out.insert(key.into(), ParamValue::Int(value));
}

/// The terminal width at `pitch`: half the pitch to 5 µm (the presets'
/// 0.2 mm at 0.4, 0.25 at 0.5), and, when the lands are estimated, at most
/// the pitch less the least copper gap (`gap`, the mask web and the mask
/// expansion on both sides; the module's mask-web rule). The current width
/// stays while it keeps those rules and is at least 3/8 of the pitch.
fn terminal_width_for(pitch: i64, gap: Option<i64>, current: Option<i64>) -> i64 {
    let most = match gap {
        Some(gap) => pitch.saturating_sub(gap),
        None => pitch - 1,
    }
    .min(pitch - 1);
    let nominal = floor_to(pitch / 2, TERMINAL_WIDTH_ROUND_NM)
        .min(most)
        .clamp(TERMINAL_WIDTH_RANGE_NM[0], TERMINAL_WIDTH_RANGE_NM[1]);
    let least = pitch.saturating_mul(TERMINAL_WIDTH_LEAST_EIGHTHS) / 8;
    keep_or(current, least, most, nominal)
}

/// The body edge `k` terminals at `pitch` run along. The row, (k − 1) ×
/// pitch + terminal width, must fit it (the module's rule), and on four
/// sides with room at each end for the crossing row's terminals (`corner`,
/// their length and pull-back). The nominal body is the first whole mm of at
/// least (k + 2) × pitch on four sides and k × pitch on two (every QFN and
/// DFN starter row is that size), and at least the row with its corners. The
/// current body stays while it holds the row and is at most 1.5 × the
/// nominal.
fn body_for(four: bool, k: i64, pitch: i64, width: i64, corner: i64) -> (i64, i64, i64) {
    let row = (k - 1).max(0).saturating_mul(pitch).saturating_add(width);
    let least = if four {
        row.saturating_add(corner.saturating_mul(2))
    } else {
        row
    };
    let rows = if four { k.saturating_add(2) } else { k };
    let nominal = ceil_to(rows.saturating_mul(pitch).max(least), MM)
        .clamp(BODY_RANGE_NM[0], BODY_RANGE_NM[1]);
    (least, nominal.saturating_mul(3) / 2, nominal)
}

/// One side of the exposed pad: `inner` is the body inside the terminals
/// across it, `most` the largest the module and the trimmed lands allow
/// (inside the terminals, the pad clearance from lands whose heels are
/// pulled back to the terminal centres). The nominal leaves twice the pad
/// clearance and 0.1 mm inside the terminals, to 0.05 mm; the current size
/// stays while it is at least 3/4 of that and at most `most`.
fn pad_for(inner: i64, most: i64, clearance: i64, current: Option<i64>) -> i64 {
    let nominal = floor_to(
        inner
            .saturating_sub(clearance.saturating_mul(2))
            .saturating_sub(PAD_MARGIN_NM),
        PAD_ROUND_NM,
    )
    .clamp(PAD_RANGE_NM[0], PAD_RANGE_NM[1]);
    let least = nominal.saturating_mul(3) / 4;
    keep_or(current, least, most.min(inner - 1), nominal)
}

/// The values that follow the rows, in one pass: the short-side count (the
/// long side's for a new QFN, 0 on two sides), the terminal width (from the
/// pitch), the body edges (from the rows) and the exposed pad (from the
/// body). Nothing for a package given terminal by terminal. Integers only;
/// a value that does not read leaves what follows it alone.
fn derive(params: &Params) -> Params {
    let mut out = Params::new();
    if matches!(params.get("terminal_numbers"), Some(ParamValue::List(l)) if !l.is_empty()) {
        return out;
    }
    let (Some(sides), Some(n), Some(pitch)) = (
        ux::text(params, "sides"),
        ux::int(params, "terminals"),
        ux::int(params, "pitch"),
    ) else {
        return out;
    };
    if !(PITCH_RANGE_NM[0]..=PITCH_RANGE_NM[1]).contains(&pitch) || !(1..=MAX_PER_SIDE).contains(&n)
    {
        return out;
    }
    let four = sides == "four";
    let m = match ux::int(params, "terminals_short") {
        _ if !four => 0,
        Some(m) if (1..=MAX_PER_SIDE).contains(&m) => m,
        _ => n,
    };
    put(&mut out, "terminals_short", m);
    // The least copper gap the module's mask-web rule keeps between
    // estimated lands; none with a given land width.
    let gap = match (
        ux::int(params, "land_width"),
        ux::int(params, "mask_web"),
        ux::int(params, v1::BOARD_MASK_EXPANSION),
    ) {
        (Some(0), Some(0), Some(_)) => Some(MIN_GANG_COPPER_GAP_NM),
        (Some(0), Some(web), Some(expansion)) => {
            Some(web.saturating_add(expansion.saturating_mul(2)).max(0))
        }
        _ => None,
    };
    let width = terminal_width_for(pitch, gap, ux::int(params, "terminal_width"));
    put(&mut out, "terminal_width", width);
    let (Some(tl), Some(pullback)) = (
        ux::int(params, "terminal_length"),
        ux::int(params, "pullback"),
    ) else {
        return out;
    };
    let corner = tl.saturating_add(pullback);
    let (least, most, nominal) = body_for(four, n, pitch, width, corner);
    let bl = keep_or(ux::int(params, "body_length"), least, most, nominal);
    put(&mut out, "body_length", bl);
    let bw = if four {
        let (least, most, nominal) = body_for(true, m, pitch, width, corner);
        keep_or(ux::int(params, "body_width"), least, most, nominal)
    } else {
        // Two sides: the width is the person's, while opposite terminals
        // do not meet across it (the module's rule); else the first whole
        // mm past them.
        let meet = corner.saturating_mul(2);
        keep_or(
            ux::int(params, "body_width"),
            meet.saturating_add(1),
            BODY_RANGE_NM[1],
            ceil_to(meet.saturating_add(1), MM),
        )
    }
    .clamp(BODY_RANGE_NM[0], BODY_RANGE_NM[1]);
    put(&mut out, "body_width", bw);
    let (Some(true), Some(clearance)) = (
        ux::flag(params, "exposed_pad"),
        ux::int(params, "pad_clearance"),
    ) else {
        return out;
    };
    // Lands sit across y on both rows; across x only on four sides.
    let heel = |body: i64| {
        body.saturating_sub(tl)
            .saturating_sub(pullback.saturating_mul(2))
            .saturating_sub(clearance.saturating_mul(2))
    };
    let tl2 = tl.saturating_mul(2);
    let (inner_x, most_x) = if four {
        (bl.saturating_sub(tl2), heel(bl))
    } else {
        (bl, bl.saturating_sub(clearance.saturating_mul(2)))
    };
    let length = pad_for(inner_x, most_x, clearance, ux::int(params, "pad_length"));
    put(&mut out, "pad_length", length);
    let width = pad_for(
        bw.saturating_sub(tl2),
        heel(bw),
        clearance,
        ux::int(params, "pad_width"),
    );
    put(&mut out, "pad_width", width);
    out
}

impl Generator for NoLead {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request, true)
    }

    fn generate_for_given_lands(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request, false)
    }

    fn derive_params(params: &Params) -> Params {
        derive(params)
    }
}

mod explicit;

#[cfg(test)]
mod tests;
