//! The gull-wing generator: moulded packages with formed leads on two
//! sides (SOIC, SOP, SSOP, TSSOP, MSOP, QSOP) or four (QFP), as a symbol,
//! package, footprint and 3D model.
//!
//! Leads are numbered counter-clockwise seen from above, from the −x end
//! of the −y row: the −y row in +x, then (four sides) the +x row in +y, the
//! +y row in −x and the −x row in −y. Each land is centred on its lead's
//! foot: as wide as the lead plus the project's gull-wing land extra (a
//! context parameter, `project.land.gull_wing_width_extra`) and 0.6 mm
//! longer than the foot (the host's estimate, an original rule of thumb,
//! not a land-pattern standard).
//!
//! The presets are the gull-wing starter table in nm, each citing the
//! JEDEC outline it follows (MS-012, MS-013, MO-150, MO-137, MO-153,
//! MO-187, MS-026), by document only.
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
    Footprint, Generation, Graphic, Lead, Opening, Package, PackageGeometry, Pad, PadShape, Param,
    ParamType, ParamValue, Params, PartOffer, Preset, Primitive, Problem, Request, Rule, Scope,
    Side, Symbol, SymbolPin, Terminal,
};
use sparksmith_generator_sdk::{Generator, export_generator};

/// The starter rows, in nm.
const PRESETS: &str = include_str!("../presets.json");

/// The generator's version (`Description::version`): 4 sets the marking
/// text at the height its preset gives (`marking_height`).
/// 5: the SDK's pin table (`pin_table`) and part numbers
/// (`part_numbers`).
/// 7: explicit land row / inner / outer span parameters and maximum body
/// dimensions for courtyard sizing.
/// 8: distinct `overall_height_max` (JEDEC dimension A, including standoff)
/// and separate nominal `envelope_nm` vs worst-case `max_envelope_nm`.
/// 9: distinct `span_max` / `span_x_max` for worst-case tip-to-tip clearance
/// and courtyard sizing while keeping nominal 3D models and `envelope_nm`.
/// 10: optional exposed thermal pad (`ep_length`, `ep_width`, `ep_body_length`,
/// `ep_body_width`, `ep_paste_percent`, `ep_terminal`) for PowerPAD/HTSSOP/HTQFP.
const VERSION: u32 = 10;

/// Most leads on one side: the part files' lead looks are named up to
/// this count, and four sides of it are the core's 512 leads of a form.
const MAX_LEADS_PER_SIDE: i64 = 128;

/// Longest length a form stores: 1000 mm.
const MAX_LENGTH_NM: i64 = 1_000 * MM;
/// Smallest positive length a form stores: 0.01 mm.
const MIN_LENGTH_NM: i64 = 10 * UM;

/// The farthest a given land may lie from its foot's centre, 5 mm.
const MAX_LAND_OFFSET_NM: i64 = 5_000_000;
/// A land is the foot plus this long (the host's estimate).
const LAND_LENGTH_EXTRA_NM: i64 = 600_000;

/// The pin-1 dot: a filled silkscreen circle of this radius beyond pad 1's
/// −x edge, clear of its mask opening by the silkscreen clearance (as the
/// host's template marks pin 1 of a package of more than two terminals).
const PIN_ONE_DOT_RADIUS_NM: i64 = 200_000;

/// The standard pitches a form offers at once: 0.4, 0.5, 0.65, 0.8 and
/// 1.27 mm.
const PITCHES_NM: [i64; 5] = [400_000, 500_000, 650_000, 800_000, 1_270_000];

/// The lead width the presets give each standard pitch (JEDEC MS-012,
/// MO-150, MO-137, MO-153, MO-187, MS-026 as the starter table cites them):
/// what `derive_params` suggests when the pitch changes.
const LEAD_WIDTHS_NM: [(i64, i64); 6] = [
    (1_270_000, 410_000),
    (800_000, 370_000),
    (650_000, 300_000),
    (635_000, 250_000),
    (500_000, 220_000),
    (400_000, 180_000),
];
/// At another pitch a lead is this many hundredths of it wide (the 0.5 and
/// 0.4 mm rows' 0.44–0.45), at most the widest preset lead, 0.41 mm.
const LEAD_WIDTH_PERCENT: i64 = 45;
const LEAD_WIDTH_MAX_NM: i64 = 410_000;

/// A two-sided body's end margin beyond its row of leads (the SOIC-14,
/// SOIC-16 and TSSOP-24 presets' 0.25–0.3 mm), the length rounded up to
/// 0.05 mm.
const TWO_SIDED_END_NM: i64 = 250_000;
const TWO_SIDED_ROUND_NM: i64 = 50_000;
/// A quad body's least margin beyond each row, rounded up to the next
/// standard MS-026 body size: every QFP preset is the first of these at
/// least its row + 2 × 0.4 mm.
const QUAD_END_NM: i64 = 400_000;
const QUAD_BODIES_MM: [i64; 10] = [5, 7, 10, 12, 14, 20, 24, 28, 32, 40];
/// How far a lead reaches beyond the body (the QFP and TSSOP presets' 1.0
/// mm), at least the foot plus a lead thickness plus 0.05 mm, so the lead
/// has room to bend.
const LEAD_REACH_NM: i64 = 1_000_000;
const BEND_MARGIN_NM: i64 = 50_000;
/// The longest reach a span keeps (the SSOP presets reach 1.25 mm).
const LEAD_REACH_MAX_NM: i64 = 1_500_000;

pub struct GullWing;

export_generator!(GullWing);

fn length(key: &str, label: &str, min_nm: i64, default: i64, group: &str) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Length {
            min_nm,
            max_nm: MAX_LENGTH_NM,
            step_nm: None,
        },
        default: ParamValue::Int(default),
        group: Some(group.into()),
        ..Param::BLANK
    }
}

fn count(key: &str, label: &str, min: i64, default: i64) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Count {
            min,
            max: MAX_LEADS_PER_SIDE,
            step: None,
        },
        default: ParamValue::Int(default),
        group: Some("leads".into()),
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
    let sides = Param {
        key: "sides".into(),
        label: "Lead rows".into(),
        help: None,
        ty: ParamType::Enum {
            choices: vec![
                Choice {
                    key: "two".into(),
                    label: "Two sides (SOIC, SSOP, TSSOP)".into(),
                },
                Choice {
                    key: "four".into(),
                    label: "Four sides (QFP)".into(),
                },
            ],
        },
        default: ParamValue::Text("two".into()),
        group: Some("leads".into()),
        ..Param::BLANK
    };
    let mut extra = length(
        "land_width_extra",
        "Land width over the lead",
        0,
        200_000,
        "lands",
    )
    .advanced();
    extra.help =
        Some("How much wider than its lead a land is; the project's land rules fill it.".into());
    extra.context = Some("project.land.gull_wing_width_extra".into());
    let mut land_width = length("land_width", "Land width", 0, 0, "lands").advanced();
    land_width.help = Some(
        "The recommended land pattern's land width; 0 for the lead plus the land rule's extra."
            .into(),
    );
    let mut land_length = length("land_length", "Land length", 0, 0, "lands").advanced();
    land_length.help =
        Some("The recommended land pattern's land length; 0 for the foot plus 0.6 mm.".into());
    let land_offset = Param {
        key: "land_offset".into(),
        label: "Land offset outward".into(),
        help: Some(
            "How far each land's centre lies outward from its foot's centre, every row alike (the recommended pattern's land span less the lead span, halved); negative is inward."
                .into(),
        ),
        ty: ParamType::Length {
            min_nm: -MAX_LAND_OFFSET_NM,
            max_nm: MAX_LAND_OFFSET_NM,
            step_nm: None,
        },
        default: ParamValue::Int(0),
        group: Some("lands".into()),
        ..Param::BLANK
    }
    .advanced();
    let mut land_row_span =
        length("land_row_span", "Land row centre span", 0, 0, "lands").advanced();
    land_row_span.help = Some(
        "Explicit centre-to-centre span between opposite land rows across y (and x on a square four-sided package); 0 uses the foot centre plus land_offset."
            .into(),
    );
    let mut land_inner_span =
        length("land_inner_span", "Land inner span", 0, 0, "lands").advanced();
    land_inner_span.help = Some(
        "Explicit inner-to-inner land extent between opposite rows; 0 when not given.".into(),
    );
    let mut land_outer_span =
        length("land_outer_span", "Land outer span", 0, 0, "lands").advanced();
    land_outer_span.help = Some(
        "Explicit outer-to-outer land extent between opposite rows; 0 when not given.".into(),
    );
    let mut body_length_max =
        length("body_length_max", "Maximum body length (x)", 0, 0, "body").advanced();
    body_length_max.help = Some(
        "Maximum body length (x) from the drawing's tolerance; 0 uses body_length. The courtyard encloses this."
            .into(),
    );
    let mut body_width_max =
        length("body_width_max", "Maximum body width (y)", 0, 0, "body").advanced();
    body_width_max.help = Some(
        "Maximum body width (y) from the drawing's tolerance; 0 uses body_width. The courtyard encloses this."
            .into(),
    );
    let mut body_height_max = length(
        "body_height_max",
        "Maximum body thickness (z, excluding standoff)",
        0,
        0,
        "body",
    )
    .advanced();
    body_height_max.help = Some(
        "Maximum moulded body thickness excluding standoff (JEDEC dimension A2); 0 uses body_height. For overall seated height including standoff (dimension A), use overall_height_max."
            .into(),
    );
    let mut overall_height_max = length(
        "overall_height_max",
        "Maximum overall seated height (z, including standoff)",
        0,
        0,
        "body",
    )
    .advanced();
    overall_height_max.help = Some(
        "Maximum overall seated height from the PCB seating plane to the top of the package (JEDEC dimension A, including standoff); 0 when not given. Preserved in the package's maximum clearance envelope."
            .into(),
    );
    let mut short = count("leads_short", "Leads per short side", 0, 0)
        .visible_when_is("sides", &["four"])
        .derived_from(&["sides"]);
    short.help = Some("Four sides only; 0 for two.".into());
    let mut span_x = length("span_x", "Lead span across x", 0, 0, "leads")
        .advanced()
        .visible_when_is("sides", &["four"])
        .derived_from(&[
            "sides",
            "leads",
            "pitch",
            "body_length",
            "lead_width",
            "foot_length",
            "lead_thickness",
        ]);
    span_x.help = Some("Four sides only: tip to tip across the short sides; 0 for two.".into());
    let mut span_max = length("span_max", "Maximum lead span across y", 0, 0, "leads").advanced();
    span_max.help = Some(
        "Maximum tip-to-tip lead span across y from the drawing's tolerance; 0 uses span. The maximum clearance envelope and courtyard enclose this."
            .into(),
    );
    let mut span_x_max = length("span_x_max", "Maximum lead span across x", 0, 0, "leads")
        .advanced()
        .visible_when_is("sides", &["four"]);
    span_x_max.help = Some(
        "Four sides only: maximum tip-to-tip lead span across x from the drawing's tolerance; 0 uses span_x. The maximum clearance envelope and courtyard enclose this."
            .into(),
    );
    let mut ep_length =
        length("ep_length", "Exposed pad length (x)", 0, 0, "exposed pad").advanced();
    ep_length.help = Some(
        "Exposed thermal pad PCB land length along x (e.g. HTSSOP PowerPAD); 0 for no exposed pad."
            .into(),
    );
    let mut ep_width =
        length("ep_width", "Exposed pad width (y)", 0, 0, "exposed pad").advanced();
    ep_width.help = Some(
        "Exposed thermal pad PCB land width along y (must clear the gull-wing inner lands); 0 for no exposed pad."
            .into(),
    );
    let mut ep_body_length = length(
        "ep_body_length",
        "3D exposed plate length (x)",
        0,
        0,
        "exposed pad",
    )
    .advanced();
    ep_body_length.help = Some(
        "Optional 3D metal thermal plate length along x on the package underside; 0 defaults to ep_length clamped inside the body."
            .into(),
    );
    let mut ep_body_width = length(
        "ep_body_width",
        "3D exposed plate width (y)",
        0,
        0,
        "exposed pad",
    )
    .advanced();
    ep_body_width.help = Some(
        "Optional 3D metal thermal plate width along y on the package underside; 0 defaults to ep_width clamped inside the body."
            .into(),
    );
    let ep_paste_percent = Param {
        key: "ep_paste_percent".into(),
        label: "Exposed pad paste coverage (%)".into(),
        help: Some(
            "Target solder-paste coverage on the exposed pad as a segmented window grid (1–99%), 100 for a single full opening, or 0 for no paste."
                .into(),
        ),
        ty: ParamType::Count {
            min: 0,
            max: 100,
            step: Some(5),
        },
        default: ParamValue::Int(60),
        group: Some("exposed pad".into()),
        ..Param::BLANK
    }
    .advanced();
    let ep_terminal = Param {
        key: "ep_terminal".into(),
        label: "Exposed pad terminal number".into(),
        help: Some(
            "Terminal designation for the exposed thermal pad (e.g. \"17\" or \"EP\"); empty defaults to pins + 1."
                .into(),
        ),
        ty: ParamType::Text { max_chars: 16 },
        default: ParamValue::Text(String::new()),
        group: Some("exposed pad".into()),
        ..Param::BLANK
    }
    .advanced();
    let mut body_height = length(
        "body_height",
        "Body thickness (excluding standoff)",
        0,
        1_450_000,
        "body",
    )
    .advanced();
    body_height.help = Some(
        "Moulded body thickness excluding standoff (JEDEC dimension A2); 0 derives body_height = overall_height_max − standoff when overall_height_max is given."
            .into(),
    );
    let mut params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        sides,
        count("leads", "Leads per long side", 1, 4),
        short,
        length("pitch", "Pitch", MIN_LENGTH_NM, 1_270_000, "leads").quick_lengths_nm(&PITCHES_NM),
        length(
            "body_length",
            "Body length (x)",
            MIN_LENGTH_NM,
            4_900_000,
            "body",
        )
        .advanced()
        .derived_from(&["sides", "leads", "pitch", "lead_width"]),
        length(
            "body_width",
            "Body width (y)",
            MIN_LENGTH_NM,
            3_900_000,
            "body",
        )
        .derived_from(&["sides", "leads_short", "pitch", "lead_width"]),
        body_length_max,
        body_width_max,
        body_height_max,
        overall_height_max,
        body_height,
        length("standoff", "Standoff", 0, 175_000, "body").advanced(),
        length(
            "span",
            "Lead span across y",
            MIN_LENGTH_NM,
            6_000_000,
            "leads",
        )
        .advanced()
        .derived_from(&[
            "sides",
            "leads_short",
            "pitch",
            "body_width",
            "lead_width",
            "foot_length",
            "lead_thickness",
        ]),
        span_x,
        span_max,
        span_x_max,
        length("lead_width", "Lead width", MIN_LENGTH_NM, 410_000, "leads")
            .advanced()
            .derived_from(&["pitch"]),
        length(
            "lead_thickness",
            "Lead thickness",
            MIN_LENGTH_NM,
            200_000,
            "leads",
        )
        .advanced(),
        length(
            "foot_length",
            "Foot length",
            MIN_LENGTH_NM,
            835_000,
            "leads",
        )
        .advanced(),
        extra,
        land_width,
        land_length,
        land_offset,
        land_row_span,
        land_inner_span,
        land_outer_span,
        ep_length,
        ep_width,
        ep_body_length,
        ep_body_width,
        ep_paste_percent,
        ep_terminal,
        Param {
            key: "pin1_bevel".into(),
            label: "Bevelled pin-1 edge".into(),
            help: Some("Two sides only: the top edge along the pin-1 row bevelled at 45°, as many SOIC outlines mark pin 1 (with the dimple).".into()),
            ty: ParamType::Bool,
            default: ParamValue::Bool(false),
            group: Some("body".into()),
            ..Param::BLANK
        }
        .advanced()
        .visible_when_is("sides", &["two"]),
    ];
    params.push(sparksmith_generator_sdk::marking::param());
    params.push(sparksmith_generator_sdk::marking::height_param());
    params.push(sparksmith_generator_sdk::marking::pin1_dot_diameter_param());
    let rule = |text: &str, fields: &[&str]| Rule {
        text: text.into(),
        fields: fields.iter().map(|f| (*f).into()).collect(),
    };
    let rules = vec![
        rule(
            "Lead width < pitch, so the leads do not touch",
            &["lead_width", "pitch"],
        ),
        rule(
            "(leads − 1) × pitch + lead width ≤ the body edge they run along",
            &["leads", "leads_short", "pitch", "lead_width"],
        ),
        rule(
            "Foot length ≤ (span − body) / 2, and more than half a lead thickness of room to bend",
            &["foot_length", "span", "span_x", "lead_thickness"],
        ),
        rule(
            "Lead thickness < body height, leaving the body more than 1.5 × its thickness above the seating plane",
            &["lead_thickness", "body_height", "standoff"],
        ),
    ];
    let offer = PartOffer {
        families: vec!["gull_wing".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: Vec::new(),
        instance_fields: Vec::new(),
    };
    Description {
        abi: v1::ABI,
        id: "gull-wing".into(),
        version: VERSION,
        title: "Gull-wing packages".into(),
        licence: "MIT OR Apache-2.0".into(),
        deterministic: true,
        capabilities: vec![Capability {
            name: v1::GENERATE_PART.into(),
            effect: Effect::None,
            title: Some("Make a gull-wing package".into()),
            params,
            rules,
            presets,
            part: Some(offer),
        }],
        needs: Vec::new(),
    }
}

/// A package's values, checked.
struct Dims {
    four: bool,
    /// Leads per long (±y) side and per short (±x) side.
    n: i64,
    m: i64,
    pitch: i64,
    body_length: i64,
    body_width: i64,
    /// Maximum body dimensions from tolerance (0: use nominal body).
    body_length_max: i64,
    body_width_max: i64,
    body_height_max: i64,
    /// Maximum overall seated height including standoff (0: not given).
    overall_height_max: i64,
    body_height: i64,
    standoff: i64,
    span: i64,
    span_x: i64,
    /// Maximum tip-to-tip lead spans from tolerance (0: use nominal span).
    span_max: i64,
    span_x_max: i64,
    lead_width: i64,
    lead_thickness: i64,
    foot_length: i64,
    land_extra: i64,
    /// The recommended land pattern's land size, outward offset, and
    /// explicit row / inner / outer spans (0: estimated / unused).
    land_width: i64,
    land_length: i64,
    land_offset: i64,
    land_row_span: i64,
    land_inner_span: i64,
    land_outer_span: i64,
    /// The pin-1 row's top edge bevelled (two sides).
    bevel: bool,
    /// Optional exposed thermal pad PCB land size (0: disabled).
    ep_length: i64,
    ep_width: i64,
    /// Optional 3D underside metal plate size (0: derive from ep_length/ep_width).
    ep_body_length: i64,
    ep_body_width: i64,
    /// Target solder-paste coverage percent on the exposed pad (0..=100).
    ep_paste_percent: i64,
    /// Explicit exposed pad terminal designation (empty: `pins + 1`).
    ep_terminal: String,
    /// Optional explicit pin-1 dot diameter override (0: auto).
    pin1_dot_diameter: i64,
}

type Point2 = [i64; 2];

/// `(i − (n − 1) / 2) × pitch`, to the nearest nanometre.
fn centred(i: i64, n: i64, pitch: i64) -> i64 {
    div_round((2 * i - (n - 1)) * pitch, 2).unwrap_or(0)
}

impl Dims {
    fn leads(&self) -> i64 {
        2 * (self.n + if self.four { self.m } else { 0 })
    }

    fn has_ep(&self) -> bool {
        self.ep_length > 0 && self.ep_width > 0
    }

    fn ep_key(&self) -> Option<String> {
        if !self.has_ep() {
            return None;
        }
        let trimmed = self.ep_terminal.trim();
        if trimmed.is_empty() {
            Some((self.leads() + 1).to_string())
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Resolved 3D exposed thermal plate dimensions `[length_x, width_y]` inside
    /// the drafted underside of the moulded body.
    fn ep_body_size(&self) -> Option<[i64; 2]> {
        if !self.has_ep() {
            return None;
        }
        // Conservative underside inset clearing the 8° mould draft on each side.
        let margin = div_round(self.body_height * 8, 100).unwrap_or(0) + 100_000;
        let max_x = (self.body_length - 2 * margin).max(MIN_LENGTH_NM);
        let max_y = (self.body_width - 2 * margin).max(MIN_LENGTH_NM);
        let bx = if self.ep_body_length > 0 {
            self.ep_body_length
        } else {
            self.ep_length.min(max_x)
        };
        let by = if self.ep_body_width > 0 {
            self.ep_body_width
        } else {
            self.ep_width.min(max_y)
        };
        Some([bx, by])
    }

    /// The envelope's outline: the body, and across the lead rows the
    /// span.
    fn outline(&self) -> Box2 {
        let length = if self.four {
            self.span_x.max(self.body_length)
        } else {
            self.body_length
        };
        Box2::centred([0, 0], [length, self.span.max(self.body_width)])
    }

    /// The maximum outline used to size the courtyard and worst-case lateral
    /// clearance envelope: encloses the nominal outline as well as
    /// `body_length_max`, `body_width_max`, `span_max`, and `span_x_max`.
    fn courtyard_outline(&self) -> Box2 {
        let length = if self.four {
            self.span_x
                .max(self.span_x_max)
                .max(self.body_length)
                .max(self.body_length_max)
        } else {
            self.body_length.max(self.body_length_max)
        };
        let width = self
            .span
            .max(self.span_max)
            .max(self.body_width)
            .max(self.body_width_max);
        Box2::centred([0, 0], [length, width])
    }

    /// Land length: explicit `land_length`, else `(outer - inner) / 2` when
    /// both extents are given, else the foot-based estimate.
    fn resolved_land_length(&self) -> i64 {
        if self.land_length > 0 {
            self.land_length
        } else if self.land_inner_span > 0 && self.land_outer_span > 0 {
            div_round(self.land_outer_span - self.land_inner_span, 2).unwrap_or(0)
        } else {
            self.foot_length + LAND_LENGTH_EXTRA_NM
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

    /// Where each lead's foot touches the seating plane, in lead order,
    /// with whether it lies on a short (±x) side.
    fn feet(&self) -> Vec<(Point2, bool)> {
        let (n, m, p) = (self.n, self.m, self.pitch);
        let reach_y = div_round(self.span - self.foot_length, 2).unwrap_or(0);
        let reach_x = div_round(self.span_x - self.foot_length, 2).unwrap_or(0);
        let mut out: Vec<(Point2, bool)> = (0..n)
            .map(|i| ([centred(i, n, p), -reach_y], false))
            .collect();
        if self.four {
            out.extend((0..m).map(|i| ([reach_x, centred(i, m, p)], true)));
        }
        out.extend((0..n).rev().map(|i| ([centred(i, n, p), reach_y], false)));
        if self.four {
            out.extend((0..m).rev().map(|i| ([-reach_x, centred(i, m, p)], true)));
        }
        out
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let mut d = Dims {
        four: args.text("sides").map_err(one)? == "four",
        n: args.int("leads").map_err(one)?,
        m: args.int("leads_short").map_err(one)?,
        pitch: args.int("pitch").map_err(one)?,
        body_length: args.int("body_length").map_err(one)?,
        body_width: args.int("body_width").map_err(one)?,
        body_length_max: args.int("body_length_max").map_err(one)?,
        body_width_max: args.int("body_width_max").map_err(one)?,
        body_height_max: args.int("body_height_max").map_err(one)?,
        overall_height_max: args.int("overall_height_max").map_err(one)?,
        body_height: args.int("body_height").map_err(one)?,
        standoff: args.int("standoff").map_err(one)?,
        span: args.int("span").map_err(one)?,
        span_x: args.int("span_x").map_err(one)?,
        span_max: args.int("span_max").map_err(one)?,
        span_x_max: args.int("span_x_max").map_err(one)?,
        lead_width: args.int("lead_width").map_err(one)?,
        lead_thickness: args.int("lead_thickness").map_err(one)?,
        foot_length: args.int("foot_length").map_err(one)?,
        land_extra: args.int("land_width_extra").map_err(one)?,
        land_width: args.int("land_width").map_err(one)?,
        land_length: args.int("land_length").map_err(one)?,
        land_offset: args.int("land_offset").map_err(one)?,
        land_row_span: args.int("land_row_span").map_err(one)?,
        land_inner_span: args.int("land_inner_span").map_err(one)?,
        land_outer_span: args.int("land_outer_span").map_err(one)?,
        bevel: args.flag("pin1_bevel").map_err(one)?,
        ep_length: args.int("ep_length").map_err(one)?,
        ep_width: args.int("ep_width").map_err(one)?,
        ep_body_length: args.int("ep_body_length").map_err(one)?,
        ep_body_width: args.int("ep_body_width").map_err(one)?,
        ep_paste_percent: args.int("ep_paste_percent").map_err(one)?,
        ep_terminal: args.text("ep_terminal").map_err(one)?.to_string(),
        pin1_dot_diameter: args
            .int(sparksmith_generator_sdk::marking::PIN1_DOT_DIAMETER_KEY)
            .map_err(one)?,
    };
    let mut problems = Vec::new();
    if d.body_height == 0 {
        if d.overall_height_max == 0 {
            problems.push(problem(
                "param.inconsistent",
                "body_height",
                "Body thickness must be at least 0.01 mm unless overall_height_max is given."
                    .into(),
            ));
        } else if d.overall_height_max <= d.standoff {
            problems.push(problem(
                "param.inconsistent",
                "overall_height_max",
                format!(
                    "Maximum overall seated height {} mm must exceed standoff {} mm when body_height is omitted (0).",
                    mm(d.overall_height_max),
                    mm(d.standoff)
                ),
            ));
        } else {
            let derived = d.overall_height_max - d.standoff;
            if derived < MIN_LENGTH_NM {
                problems.push(problem(
                    "param.inconsistent",
                    "overall_height_max",
                    format!(
                        "Maximum overall seated height {} mm minus standoff {} mm leaves body thickness {} mm (< 0.01 mm).",
                        mm(d.overall_height_max),
                        mm(d.standoff),
                        mm(derived)
                    ),
                ));
            } else {
                d.body_height = derived;
            }
        }
    } else if d.body_height < MIN_LENGTH_NM {
        problems.push(problem(
            "param.out_of_range",
            "body_height",
            format!(
                "Body thickness {} mm must be at least 0.01 mm (or 0 to derive from overall_height_max).",
                mm(d.body_height)
            ),
        ));
    }
    let mut rule = |ok: bool, field: &str, message: String| {
        if !ok {
            problems.push(problem("param.inconsistent", field, message));
        }
    };
    let t = d.lead_thickness;
    // A row of `k` leads at the pitch must fit along `edge`.
    let fits = |k: i64, edge: i64| (k - 1) * d.pitch + d.lead_width <= edge;
    rule(
        d.pitch > d.lead_width,
        "lead_width",
        format!(
            "Leads {} mm wide touch at a pitch of {} mm.",
            mm(d.lead_width),
            mm(d.pitch)
        ),
    );
    rule(
        fits(d.n, d.body_length),
        "leads",
        format!(
            "{} leads at {} mm do not fit along the {} mm body length.",
            d.n,
            mm(d.pitch),
            mm(d.body_length)
        ),
    );
    // Leads leave the body at mid-height, more than a thickness above the
    // seating plane: standoff + height / 2 − t / 2 > t.
    if d.body_height >= MIN_LENGTH_NM {
        rule(
            t < d.body_height && 2 * d.standoff + d.body_height > 3 * t,
            "lead_thickness",
            format!(
                "Leads {} mm thick do not fit a body {} mm high on a {} mm standoff.",
                mm(t),
                mm(d.body_height),
                mm(d.standoff)
            ),
        );
    }
    // Across each pair of rows: the span reaches past the body, the foot
    // lies outside it and the lead has more than half a thickness per side to
    // bend (keeping the foot's inner miter clear of the body wall).
    let mut across = vec![("span", d.span, d.body_width, "width")];
    if d.four {
        across.push(("span_x", d.span_x, d.body_length, "length"));
    }
    for (field, span, body, what) in across {
        rule(
            span > body
                && 2 * d.foot_length <= span - body
                && span - body - 2 * d.foot_length > t,
            field,
            format!(
                "A span of {} mm leaves no room outside the body {what} of {} mm for {} mm feet and the bend of {} mm leads.",
                mm(span),
                mm(body),
                mm(d.foot_length),
                mm(t)
            ),
        );
    }
    if d.four {
        rule(
            d.m >= 1,
            "leads_short",
            "Each short side of a four-sided package needs a lead.".into(),
        );
        rule(
            fits(d.m, d.body_width),
            "leads_short",
            format!(
                "{} leads at {} mm do not fit along the {} mm body width.",
                d.m,
                mm(d.pitch),
                mm(d.body_width)
            ),
        );
    } else {
        rule(
            d.m == 0 && d.span_x == 0 && d.span_x_max == 0,
            "leads_short",
            "A two-sided package has no short-side leads or span (0).".into(),
        );
    }
    rule(
        d.span_max == 0 || d.span_max >= d.span,
        "span_max",
        format!(
            "Maximum lead span {} mm is shorter than lead span {} mm.",
            mm(d.span_max),
            mm(d.span)
        ),
    );
    rule(
        d.span_x_max == 0 || (d.four && d.span_x_max >= d.span_x),
        "span_x_max",
        format!(
            "Maximum x lead span {} mm is shorter than x lead span {} mm.",
            mm(d.span_x_max),
            mm(d.span_x)
        ),
    );
    rule(
        d.body_length_max == 0 || d.body_length_max >= d.body_length,
        "body_length_max",
        format!(
            "Maximum body length {} mm is shorter than body length {} mm.",
            mm(d.body_length_max),
            mm(d.body_length)
        ),
    );
    rule(
        d.body_width_max == 0 || d.body_width_max >= d.body_width,
        "body_width_max",
        format!(
            "Maximum body width {} mm is shorter than body width {} mm.",
            mm(d.body_width_max),
            mm(d.body_width)
        ),
    );
    rule(
        d.body_height_max == 0 || d.body_height_max >= d.body_height,
        "body_height_max",
        format!(
            "Maximum body thickness {} mm is shorter than body thickness {} mm.",
            mm(d.body_height_max),
            mm(d.body_height)
        ),
    );
    let nominal_height = d.standoff + d.body_height;
    rule(
        d.overall_height_max == 0 || d.overall_height_max >= nominal_height,
        "overall_height_max",
        format!(
            "Maximum overall seated height {} mm is shorter than nominal seated height {} mm (standoff {} mm + body thickness {} mm).",
            mm(d.overall_height_max),
            mm(nominal_height),
            mm(d.standoff),
            mm(d.body_height)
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
    let any_ep = d.ep_length > 0 || d.ep_width > 0;
    if !any_ep {
        rule(
            d.ep_body_length == 0,
            "ep_body_length",
            "ep_body_length requires ep_length and ep_width > 0.".into(),
        );
        rule(
            d.ep_body_width == 0,
            "ep_body_width",
            "ep_body_width requires ep_length and ep_width > 0.".into(),
        );
        rule(
            d.ep_terminal.trim().is_empty(),
            "ep_terminal",
            "ep_terminal requires ep_length and ep_width > 0.".into(),
        );
    } else {
        rule(
            d.ep_length >= MIN_LENGTH_NM,
            "ep_length",
            "Exposed pad requires both ep_length and ep_width >= 0.01 mm.".into(),
        );
        rule(
            d.ep_width >= MIN_LENGTH_NM,
            "ep_width",
            "Exposed pad requires both ep_length and ep_width >= 0.01 mm.".into(),
        );
        rule(
            d.ep_body_length == 0
                || (d.ep_body_length >= MIN_LENGTH_NM && d.ep_body_length < d.body_length),
            "ep_body_length",
            format!(
                "3D exposed plate length {} mm must be smaller than body length {} mm.",
                mm(d.ep_body_length),
                mm(d.body_length)
            ),
        );
        rule(
            d.ep_body_width == 0
                || (d.ep_body_width >= MIN_LENGTH_NM && d.ep_body_width < d.body_width),
            "ep_body_width",
            format!(
                "3D exposed plate width {} mm must be smaller than body width {} mm.",
                mm(d.ep_body_width),
                mm(d.body_width)
            ),
        );
        let ep_term = d.ep_terminal.trim();
        if !ep_term.is_empty() {
            let collides = ep_term
                .parse::<i64>()
                .is_ok_and(|k| (1..=d.leads()).contains(&k));
            rule(
                !ep_term.chars().any(char::is_control) && !collides,
                "ep_terminal",
                format!(
                    "Exposed pad terminal \"{ep_term}\" must be printable and distinct from lead numbers 1..={}.",
                    d.leads()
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

/// A length in mm as people write it: at least one decimal, at most as
/// many as it needs (1.27, 0.5, 0.635).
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

fn pads(d: &Dims) -> Vec<Pad> {
    let explicit_span = d.explicit_row_span();
    let land = [
        if d.land_width > 0 {
            d.land_width
        } else {
            d.lead_width + d.land_extra
        },
        d.resolved_land_length(),
    ];
    let default_reach_y = div_round(d.span - d.foot_length, 2).unwrap_or(0);
    d.feet()
        .into_iter()
        .enumerate()
        .map(|(k, (foot, short_side))| {
            // Outward from the body, along the row's normal.
            let at = if let Some(row_span) = explicit_span {
                let half = div_round(row_span, 2).unwrap_or(0);
                if short_side {
                    if d.span_x == d.span {
                        [foot[0].signum() * half, foot[1]]
                    } else {
                        let offset = half - default_reach_y;
                        [foot[0] + foot[0].signum() * offset, foot[1]]
                    }
                } else {
                    [foot[0], foot[1].signum() * half]
                }
            } else if short_side {
                [foot[0] + foot[0].signum() * d.land_offset, foot[1]]
            } else {
                [foot[0], foot[1] + foot[1].signum() * d.land_offset]
            };
            let key = (k + 1).to_string();
            Pad {
                terminal: key.clone(),
                key,
                shape: PadShape::Rect {
                    size: if short_side { [land[1], land[0]] } else { land },
                },
                at,
                rot_mdeg: 0,
                side: Side::Top,
                hole: None,
                mask: Opening::Default,
                paste: Opening::Default,
                number: None,
                kind: None,
            }
        })
        .collect()
}

/// Integer square root of `n` (pure integer, deterministic for WASM).
fn isqrt_u128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Solder-paste opening for an exposed thermal pad: segmented window grid for
/// `1..=99`%, full opening for `100`%, or no paste for `0`%.
fn ep_paste_opening(ep_length: i64, ep_width: i64, percent: i64) -> Opening {
    if percent <= 0 {
        return Opening::None;
    }
    if percent >= 100 {
        return Opening::Default;
    }
    const TARGET_CELL_NM: i64 = 1_500_000;
    let mut cols = ((ep_length + TARGET_CELL_NM - 1) / TARGET_CELL_NM).clamp(1, 8);
    let mut rows = ((ep_width + TARGET_CELL_NM - 1) / TARGET_CELL_NM).clamp(1, 8);
    if cols == 1 && rows == 1 && ep_length.max(ep_width) >= TARGET_CELL_NM {
        if ep_length >= ep_width {
            cols = 2;
        } else {
            rows = 2;
        }
    }
    let pct_u128 = u128::try_from(percent).unwrap_or(60);
    let scale_ppm = i64::try_from(isqrt_u128(pct_u128 * 10_000_000_000)).unwrap_or(774_596);
    let cell_w = ep_length / cols;
    let cell_h = ep_width / rows;
    let max_w = (cell_w - 2 * UM).max(MIN_LENGTH_NM);
    let max_h = (cell_h - 2 * UM).max(MIN_LENGTH_NM);
    let win_w = div_round(cell_w * scale_ppm, 1_000_000)
        .unwrap_or(max_w)
        .clamp(MIN_LENGTH_NM, max_w);
    let win_h = div_round(cell_h * scale_ppm, 1_000_000)
        .unwrap_or(max_h)
        .clamp(MIN_LENGTH_NM, max_h);
    let hw = win_w / 2;
    let hh = win_h / 2;
    let mut windows = Vec::with_capacity(usize::try_from(cols * rows).unwrap_or(1));
    for r in 0..rows {
        let cy = centred(r, rows, cell_h);
        for c in 0..cols {
            let cx = centred(c, cols, cell_w);
            windows.push(v1::Window::Rect {
                min: [cx - hw, cy - hh],
                max: [cx + hw, cy + hh],
                radius_nm: 0,
            });
        }
    }
    Opening::Windows(windows)
}

/// A rectangle with the first half of the pins down its left side and the
/// rest up its right side, on the symbol grid, the designator above and
/// the name below (the host's IC box). Pin names of at most three
/// characters (512 leads) always fit its four-module width.
fn symbol(keys: &[String]) -> Symbol {
    let pins = i64::try_from(keys.len()).unwrap_or(0);
    let module = draw::MODULE_NM;
    let left = (pins + 1) / 2;
    let rows = left.max(1);
    let top = (rows - 1) / 2 * module;
    let mut d = Drawing::default();
    d.shape(
        Primitive::Rect {
            min: [-2 * module, top - rows * module],
            max: [2 * module, top + module],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    d.labels(top + module, top - rows * module);
    for (idx, key) in keys.iter().enumerate() {
        let k = i64::try_from(idx).unwrap_or(0);
        let (at, rot_mdeg) = if k < left {
            ([-3 * module, top - k * module], RIGHT)
        } else {
            ([3 * module, top - (pins - 1 - k) * module], LEFT)
        };
        d.pins.push(SymbolPin {
            terminal: key.clone(),
            at,
            length_nm: module,
            rot_mdeg,
            show_name: true,
            show_number: true,
        });
    }
    Symbol {
        units: vec![d.unit("A")],
    }
}

/// The SHA-256 of each part file in the bundle (`parts/`), written by the
/// build script.
mod parts {
    include!(concat!(env!("OUT_DIR"), "/parts.rs"));
}

/// The package's 3D model: the bundle's two-sided or four-sided part file
/// (a moulded body on its standoff, cut round the roots of formed leads
/// that leave it at mid-height, bend down and end in a flat foot on the
/// seating plane; rounded corners and top edges and a pin-1 dimple, each
/// derived in the file from these values), every dimension given.
fn model(d: &Dims) -> v1::Model {
    let mut values = v1::Params::new();
    let mut set = |name: &str, v: i64| {
        values.insert(name.into(), ParamValue::Int(v));
    };
    set("leads", d.n);
    set("pitch", d.pitch);
    set("body_length", d.body_length);
    set("body_width", d.body_width);
    set("body_height", d.body_height);
    set("standoff", d.standoff);
    set("span", d.span);
    set("lead_width", d.lead_width);
    set("lead_thickness", d.lead_thickness);
    set("foot_length", d.foot_length);
    if d.four {
        set("leads_short", d.m);
        set("span_x", d.span_x);
    }
    if let Some([ep_bx, ep_by]) = d.ep_body_size() {
        set("ep_body_length", ep_bx);
        set("ep_body_width", ep_by);
    }
    if d.pin1_dot_diameter > 0 {
        let short = d.body_length.min(d.body_width);
        let max_r = div_round(short, 6).unwrap_or(0).max(1);
        let r = div_round(d.pin1_dot_diameter, 2)
            .unwrap_or(1)
            .clamp(1, max_r);
        set("dimple_radius", r);
    }
    let asset = match (d.four, d.bevel, d.has_ep()) {
        (true, _, false) => parts::GULL_WING_FOUR_SIDED,
        (true, _, true) => parts::GULL_WING_FOUR_SIDED_EP,
        (false, true, false) => parts::GULL_WING_TWO_SIDED_BEVEL,
        (false, true, true) => parts::GULL_WING_TWO_SIDED_BEVEL_EP,
        (false, false, false) => parts::GULL_WING_TWO_SIDED,
        (false, false, true) => parts::GULL_WING_TWO_SIDED_EP,
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

/// The part's name, e.g. "SO-8 1.27 mm, 4.9 × 3.9 mm body" or "QFP-64
/// 0.5 mm, 10.0 × 10.0 mm body".
fn name(d: &Dims) -> String {
    let base = format!(
        "{}-{} {} mm, {} × {} mm body",
        if d.four { "QFP" } else { "SO" },
        d.leads(),
        mm(d.pitch),
        mm(d.body_length),
        mm(d.body_width)
    );
    if d.has_ep() {
        format!("{base}, EP {} × {} mm", mm(d.ep_length), mm(d.ep_width))
    } else {
        base
    }
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let mut pads = pads(&d);
    if let Some(target_span) = d.explicit_row_span() {
        for (pad, (_, short_side)) in pads.iter().zip(d.feet()) {
            let actual_span = if short_side {
                if d.span_x == d.span {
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
    if let Some(ep_key) = d.ep_key() {
        let ep_box = Box2::centred([0, 0], [d.ep_length, d.ep_width]);
        for (pad, (_, short_side)) in pads.iter().zip(d.feet()) {
            let b = land::pad_box(pad);
            let overlaps = ep_box.min[0] <= b.max[0]
                && b.min[0] <= ep_box.max[0]
                && ep_box.min[1] <= b.max[1]
                && b.min[1] <= ep_box.max[1];
            if overlaps {
                let field = if short_side { "ep_length" } else { "ep_width" };
                return Err(vec![problem(
                    "param.inconsistent",
                    field,
                    format!(
                        "Exposed pad {} × {} mm overlaps gull-wing lead pad {}.",
                        mm(d.ep_length),
                        mm(d.ep_width),
                        pad.key
                    ),
                )]);
            }
        }
        pads.push(Pad {
            terminal: ep_key.clone(),
            key: ep_key,
            shape: PadShape::Rect {
                size: [d.ep_length, d.ep_width],
            },
            at: [0, 0],
            rot_mdeg: 0,
            side: Side::Top,
            hole: None,
            mask: Opening::Default,
            paste: ep_paste_opening(d.ep_length, d.ep_width, d.ep_paste_percent),
            number: None,
            kind: None,
        });
    }
    let outline = d.outline();
    let courtyard = land::courtyard(&pads, Some(d.courtyard_outline())).unwrap_or_default();
    let top = courtyard
        .iter()
        .map(|p| p[1])
        .max()
        .unwrap_or(outline.max[1]);
    let mut silk = land::silk_outline(&pads, outline, mask_expansion);
    silk.push(land::silk_designator(outline, top));
    let silk_dot_r =
        sparksmith_generator_sdk::marking::pin1_dot_radius(&args, PIN_ONE_DOT_RADIUS_NM)
            .map_err(|p| vec![p])?;
    if d.leads() > 2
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
                        - 2 * silk_dot_r,
                    first.at[1],
                ],
                radius_nm: silk_dot_r,
            },
            stroke_nm: 0,
            fill: Fill::Solid,
        });
    }
    let mut keys: Vec<String> = (1..=d.leads()).map(|k| k.to_string()).collect();
    if let Some(ep_key) = d.ep_key() {
        keys.push(ep_key);
    }
    let size = outline.size();
    let max_size = d.courtyard_outline().size();
    let nominal_envelope = [size[0], size[1], d.standoff + d.body_height];
    let max_envelope = [
        max_size[0],
        max_size[1],
        (d.standoff + d.body_height.max(d.body_height_max)).max(d.overall_height_max),
    ];
    let package = Package {
        ports: Vec::new(),
        terminals: keys.clone(),
        geometry: PackageGeometry {
            envelope_nm: nominal_envelope,
            max_envelope_nm: (max_envelope != nominal_envelope).then_some(max_envelope),
            seating_nm: 0,
            leads: pads
                .iter()
                .map(|p| Lead {
                    key: p.key.clone(),
                    contact: [p.at[0], p.at[1], 0],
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
        assembly: land::assembly(outline),
        keepouts: Vec::new(),
    };
    let component_part = request.scope == Scope::Component;
    Ok(Generation {
        orderable: Vec::new(),
        marking: sparksmith_generator_sdk::marking::of(&args, false).map_err(|p| vec![p])?,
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
            name: name(&d),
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
        notes: vec![
            if d.land_inner_span > 0 && d.land_outer_span > 0 {
                let span = d.explicit_row_span().unwrap_or(0);
                format!(
                    "Lands use the derived row span ({} + {}) / 2 = {} mm; confirm them against \
                     the package's recommended land pattern.",
                    mm(d.land_outer_span),
                    mm(d.land_inner_span),
                    mm(span)
                )
            } else if d.land_width > 0
                || d.land_length > 0
                || d.land_offset != 0
                || d.explicit_row_span().is_some()
            {
                "Lands are the given land size and offset; confirm them against the package's \
             recommended land pattern."
                    .into()
            } else {
                "Lands are estimated from the leads (the foot + 0.6 mm long, the lead plus the land \
             rule's extra wide); confirm them against the package's recommended land pattern."
                    .into()
            },
        ],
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

/// `current` when it lies in `[low, high]`, else `nominal`: a derived value
/// keeps what the person (or the preset) chose while it still suits the
/// drivers, so only a change that needs it moves it.
fn keep_or(current: Option<i64>, low: i64, high: i64, nominal: i64) -> i64 {
    match current {
        Some(v) if (low..=high).contains(&v) => v,
        _ => nominal,
    }
}

/// The lead width at `pitch`: the presets' width for a standard pitch,
/// else 45 % of it up to 0.41 mm, to 0.01 mm. The current width stays while
/// it is within a quarter of that and narrower than the pitch.
fn lead_width_for(pitch: i64, current: Option<i64>) -> i64 {
    let nominal = LEAD_WIDTHS_NM
        .iter()
        .find(|(p, _)| *p == pitch)
        .map_or_else(
            || {
                let w = pitch.saturating_mul(LEAD_WIDTH_PERCENT) / 100;
                (w / (10 * UM) * (10 * UM)).min(LEAD_WIDTH_MAX_NM)
            },
            |(_, w)| *w,
        )
        .max(MIN_LENGTH_NM);
    let low = nominal.saturating_mul(3) / 4;
    let high = (nominal.saturating_mul(5) / 4).min(pitch - 1);
    keep_or(current, low, high, nominal)
}

/// The body edge `k` leads at `pitch` run along. The row, the lead width
/// plus (k − 1) × pitch, must fit it (the module's rule); a nominal body is the row
/// plus 2 × 0.25 mm rounded up to 0.05 mm on two sides, and on four the
/// first standard MS-026 size of the row plus 2 × 0.4 mm. The current body
/// stays while it holds the row and is at most 1.5 × the nominal.
fn body_for(four: bool, k: i64, pitch: i64, lead_width: i64, current: Option<i64>) -> i64 {
    let row = (k - 1)
        .max(0)
        .saturating_mul(pitch)
        .saturating_add(lead_width);
    let nominal = if four {
        let least = row.saturating_add(2 * QUAD_END_NM);
        if least <= 4 * MM {
            ceil_to(least, MM)
        } else {
            QUAD_BODIES_MM
                .iter()
                .map(|s| s * MM)
                .find(|s| *s >= least)
                .unwrap_or_else(|| ceil_to(least, MM))
        }
    } else {
        ceil_to(row.saturating_add(2 * TWO_SIDED_END_NM), TWO_SIDED_ROUND_NM)
    };
    let nominal = nominal.clamp(MIN_LENGTH_NM, MAX_LENGTH_NM);
    keep_or(current, row, nominal.saturating_mul(3) / 2, nominal)
}

/// The lead span across a body edge `body`: the body plus 2 × the reach,
/// 1.0 mm or the foot + a lead thickness + 0.05 mm if more. The current
/// span stays while its reach leaves the lead more than half a thickness to
/// bend beyond its foot (the module's rule) and is at most 1.5 mm.
fn span_for(body: i64, foot: i64, thickness: i64, current: Option<i64>) -> i64 {
    let least = foot.saturating_add(thickness);
    let reach = LEAD_REACH_NM.max(least.saturating_add(BEND_MARGIN_NM));
    let nominal = body
        .saturating_add(reach.saturating_mul(2))
        .clamp(MIN_LENGTH_NM, MAX_LENGTH_NM);
    let min_span = body
        .saturating_add(foot.saturating_mul(2))
        .saturating_add(thickness)
        .saturating_add(1);
    keep_or(
        current,
        min_span,
        body.saturating_add(LEAD_REACH_MAX_NM.saturating_mul(2)),
        nominal,
    )
}

fn put(out: &mut Params, key: &str, value: i64) {
    out.insert(key.into(), ParamValue::Int(value));
}

/// The values that follow the lead count, sides and pitch, in one pass:
/// the short-side count (the long side's for a new quad, 0 on two sides),
/// the lead width (from the pitch), the body edges (from the rows), and the
/// spans (from the body edges). Integers only; a value that does not read
/// leaves what follows it alone.
fn derive(params: &Params) -> Params {
    let mut out = Params::new();
    let (Some(sides), Some(n), Some(pitch)) = (
        ux::text(params, "sides"),
        ux::int(params, "leads"),
        ux::int(params, "pitch"),
    ) else {
        return out;
    };
    if pitch < MIN_LENGTH_NM || !(1..=MAX_LEADS_PER_SIDE).contains(&n) {
        return out;
    }
    let four = sides == "four";
    let m = match ux::int(params, "leads_short") {
        _ if !four => 0,
        Some(m) if (1..=MAX_LEADS_PER_SIDE).contains(&m) => m,
        _ => n,
    };
    put(&mut out, "leads_short", m);
    let lead_width = lead_width_for(pitch, ux::int(params, "lead_width"));
    put(&mut out, "lead_width", lead_width);
    let body_length = body_for(four, n, pitch, lead_width, ux::int(params, "body_length"));
    put(&mut out, "body_length", body_length);
    let body_width = if four {
        let w = body_for(true, m, pitch, lead_width, ux::int(params, "body_width"));
        put(&mut out, "body_width", w);
        Some(w)
    } else {
        ux::int(params, "body_width")
    };
    let (Some(foot), Some(thickness)) = (
        ux::int(params, "foot_length"),
        ux::int(params, "lead_thickness"),
    ) else {
        return out;
    };
    if let Some(w) = body_width {
        put(
            &mut out,
            "span",
            span_for(w, foot, thickness, ux::int(params, "span")),
        );
    }
    let span_x = if four {
        span_for(body_length, foot, thickness, ux::int(params, "span_x"))
    } else {
        0
    };
    put(&mut out, "span_x", span_x);
    out
}

impl Generator for GullWing {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }

    fn derive_params(params: &Params) -> Params {
        derive(params)
    }
}

#[cfg(test)]
mod tests;
