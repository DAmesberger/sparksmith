//! The FFC/FPC ZIF receptacle generator: parametric surface-mount flat-flex
//! zero-insertion-force connectors (horizontal flip-lock and vertical
//! top-entry, bottom/top/dual contact) with mechanical solder-down retention
//! tabs (`PadKind::Mechanical`, no electrical `MP` terminal) and a first-class
//! `ffc_slot` mating port.
//!
//! Frame: the origin `[0, 0, 0]` sits on the board seating plane (`z = 0`) at
//! the centre of the housing body. Signal pins `1..=N` run along `X` (pin 1 at
//! `-X`, pin N at `+X`), SMD signal tails exit towards `+Y`, and for horizontal
//! entry the FFC slot mouth opens towards `-Y` (`NEG_Y`) at `z = slot_z`. For
//! vertical entry the FFC slot mouth opens straight up (`POS_Z`) at
//! `[0, 0, body_height]`.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::args::{Args, checked, problem};
use sparksmith_generator_sdk::draw::{self, Drawing, RIGHT};
use sparksmith_generator_sdk::land::{self, Box2};
use sparksmith_generator_sdk::ports::{self, FfcZifSpec};
use sparksmith_generator_sdk::units::{MM, UM, div_round};
use sparksmith_generator_sdk::ux::{self, ParamUx};
use sparksmith_generator_sdk::v1::{
    self, BindingEntry, Capability, Choice, Component, ContactSide, Description, Direction, Effect,
    EntryOrientation, Fill, Footprint, Generation, Grammar, Graphic, Lead, Opening, Package,
    PackageGeometry, Pad, PadKind, PadShape, Param, ParamType, ParamValue, PartOffer, Preset,
    Primitive, Problem, Request, Rule, Scope, Side, Symbol, SymbolPin, Terminal, VisibleWhen,
};
use sparksmith_generator_sdk::{Generator, export_generator};

/// The presets, in nm, with their citations.
const PRESETS: &str = include_str!("../presets.json");

/// The generator's version (`Description::version`).
const VERSION: u32 = 1;

/// Supported contact positions.
const MIN_POSITIONS: i64 = 4;
const MAX_POSITIONS: i64 = 60;

/// Supported pitch range (0.30 mm to 1.25 mm).
const MIN_PITCH_NM: i64 = 300 * UM;
const MAX_PITCH_NM: i64 = 1_250_000;

/// Pitch threshold separating fine-pitch (0.3–0.65 mm) and coarse-pitch (0.8–1.25 mm)
/// housing proportions.
const FINE_PITCH_MAX_NM: i64 = 650 * UM;

/// Quick-pick pitches offered in the form (0.5 mm and 1.0 mm).
const PITCHES_NM: [i64; 2] = [500_000, 1_000_000];

/// Quick-pick contact counts offered in the form.
const POSITION_CHIPS: [i64; 7] = [6, 10, 16, 20, 24, 30, 40];

/// Standard FFC/FPC cable thickness acceptance window (0.30 ± 0.03 mm).
const CABLE_THICKNESS_MIN_NM: i64 = 270 * UM;
const CABLE_THICKNESS_MAX_NM: i64 = 330 * UM;

/// Housing bottom clearance above the seating plane.
const STANDOFF_NM: i64 = 50 * UM;

/// Contact beam thickness and retention tab sheet thickness.
const LEAD_THICKNESS_NM: i64 = 120 * UM;
const TAB_THICKNESS_NM: i64 = 150 * UM;

/// Vertical slot opening thickness along Y.
const VERTICAL_SLOT_THICKNESS_NM: i64 = 800 * UM;

/// Pin-1 dot radius on silkscreen.
const PIN_ONE_DOT_RADIUS_NM: i64 = 150 * UM;

/// Symbol pin-number spacing constants (matches wire-to-board / header).
const PIN_NUMBER_ADVANCE_NM: i64 = 900 * UM;
const PIN_NUMBER_CLEARANCE_NM: i64 = 400 * UM;

/// Maximum coordinate accepted by `derive_params` to avoid overflow.
const READ_LIMIT_NM: i64 = 200 * MM;

pub struct FfcZif;

export_generator!(FfcZif);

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
        ..Param::BLANK
    }
}

fn choice(key: &str, label: &str) -> Choice {
    Choice {
        key: key.into(),
        label: label.into(),
    }
}

fn pick(key: &str, label: &str, choices: Vec<Choice>, default: &str, group: &str) -> Param {
    Param {
        key: key.into(),
        label: label.into(),
        help: None,
        ty: ParamType::Enum { choices },
        default: ParamValue::Text(default.into()),
        group: Some(group.into()),
        ..Param::BLANK
    }
}

fn description() -> Description {
    description_with(sparksmith_generator_sdk::presets(PRESETS).unwrap_or_default())
}

/// Defaults match Würth WR-FPC 68711614522 (16p, 0.5 mm, horizontal, bottom contact).
fn description_with(presets: Vec<Preset>) -> Description {
    let params = vec![
        land::mask_expansion_param(include!("../../standalone-mask-expansion-nm.json")),
        Param {
            key: "positions".into(),
            label: "Positions".into(),
            help: None,
            ty: ParamType::Count {
                min: MIN_POSITIONS,
                max: MAX_POSITIONS,
                step: None,
            },
            default: ParamValue::Int(16),
            group: Some("interface".into()),
            ..Param::BLANK
        }
        .quick_values(POSITION_CHIPS.iter().map(|&n| ParamValue::Int(n)).collect()),
        length(
            "pitch",
            "Pitch",
            MIN_PITCH_NM,
            MAX_PITCH_NM,
            500 * UM,
            "interface",
        )
        .quick_lengths_nm(&PITCHES_NM),
        pick(
            "contact_side",
            "Contact side",
            vec![
                choice("bottom", "Bottom contact"),
                choice("top", "Top contact"),
                choice("dual", "Dual contact (top & bottom)"),
            ],
            "bottom",
            "interface",
        ),
        pick(
            "entry",
            "Entry",
            vec![
                choice("horizontal", "Horizontal (right-angle flip-lock)"),
                choice("vertical", "Vertical (top-entry)"),
            ],
            "horizontal",
            "interface",
        ),
        length(
            "body_length",
            "Housing length (along pins)",
            4 * MM,
            100 * MM,
            13_500_000,
            "housing",
        )
        .advanced()
        .derived_from(&["positions", "pitch"]),
        length(
            "body_depth",
            "Housing depth (across pins)",
            2_500_000,
            15 * MM,
            5_400_000,
            "housing",
        )
        .advanced()
        .derived_from(&["pitch", "entry"]),
        length(
            "body_height",
            "Housing height above board",
            1_200_000,
            12 * MM,
            2_000_000,
            "housing",
        )
        .advanced()
        .derived_from(&["pitch", "entry"]),
        length(
            "slot_z",
            "Slot mouth centre height",
            500 * UM,
            8 * MM,
            900 * UM,
            "housing",
        )
        .advanced()
        .visible_when(VisibleWhen::Equals {
            param: "entry".into(),
            values: vec![ParamValue::Text("horizontal".into())],
        })
        .derived_from(&["pitch", "entry"]),
        length(
            "engagement",
            "ZIF cable insertion depth",
            1_000_000,
            6 * MM,
            2_200_000,
            "housing",
        )
        .advanced()
        .derived_from(&["pitch"]),
        length(
            "land_width",
            "Signal land width",
            120 * UM,
            1_000_000,
            300 * UM,
            "lands",
        )
        .advanced()
        .derived_from(&["pitch"]),
        length(
            "land_length",
            "Signal land length",
            600 * UM,
            4 * MM,
            1_300_000,
            "lands",
        )
        .advanced()
        .derived_from(&["pitch"]),
        length(
            "tab_land_width",
            "Retention tab land width",
            600 * UM,
            5 * MM,
            1_800_000,
            "lands",
        )
        .advanced()
        .derived_from(&["pitch", "entry"]),
        length(
            "tab_land_length",
            "Retention tab land length",
            800 * UM,
            5 * MM,
            2_200_000,
            "lands",
        )
        .advanced()
        .derived_from(&["pitch", "entry"]),
    ];
    let rules = vec![
        Rule {
            text: "Signal land width must be strictly narrower than contact pitch.".into(),
            fields: vec!["land_width".into(), "pitch".into()],
        },
        Rule {
            text: "Housing length must enclose the FFC slot and both retention tabs.".into(),
            fields: vec![
                "positions".into(),
                "pitch".into(),
                "body_length".into(),
                "tab_land_width".into(),
            ],
        },
        Rule {
            text: "Slot height and cable insertion depth must fit within the housing.".into(),
            fields: vec![
                "slot_z".into(),
                "engagement".into(),
                "body_depth".into(),
                "body_height".into(),
            ],
        },
    ];
    let offer = PartOffer {
        families: vec!["ffc_zif".into(), "fpc_zif".into()],
        scopes: vec![Scope::Component, Scope::Package],
        grammar: vec![Grammar {
            scope: Scope::Component,
            patterns: vec![
                "ffc zif {positions} {pitch:length}?".into(),
                "fpc zif {positions} {pitch:length}?".into(),
            ],
            examples: vec!["ffc zif 16 0.5mm".into(), "fpc zif 24 0.5mm".into()],
        }],
        instance_fields: Vec::new(),
    };
    Description {
        abi: v1::ABI,
        id: "ffc-zif".into(),
        version: VERSION,
        title: "FFC/FPC ZIF receptacles".into(),
        licence: "MIT OR Apache-2.0".into(),
        deterministic: true,
        capabilities: vec![Capability {
            name: v1::GENERATE_PART.into(),
            effect: Effect::None,
            title: Some("Make an FFC/FPC ZIF receptacle".into()),
            params,
            rules,
            presets,
            part: Some(offer),
        }],
        needs: Vec::new(),
    }
}

fn half(v: i64) -> i64 {
    div_round(v, 2).unwrap_or(0)
}

fn centred(i: i64, n: i64, pitch: i64) -> i64 {
    div_round((2 * i - (n - 1)) * pitch, 2).unwrap_or(0)
}

fn share(v: i64, num: i64, den: i64) -> i64 {
    div_round(v.saturating_mul(num), den).unwrap_or(0)
}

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

/// Parametric defaults derived from `(positions, pitch, entry)`.
struct Defaults {
    body_length: i64,
    body_depth: i64,
    body_height: i64,
    slot_z: i64,
    engagement: i64,
    land_width: i64,
    land_length: i64,
    tab_land_width: i64,
    tab_land_length: i64,
}

fn derived_defaults(positions: i64, pitch: i64, entry: EntryOrientation) -> Defaults {
    let fine = pitch <= FINE_PITCH_MAX_NM;
    let row = (positions - 1) * pitch;
    let body_end = if fine { 3_000_000 } else { 3_500_000 };
    let body_length = row + 2 * body_end;
    let land_width = share(pitch, 3, 5).clamp(120 * UM, 1_000_000);
    let land_length = if fine { 1_300_000 } else { 1_800_000 };
    let engagement = if fine { 2_200_000 } else { 2_500_000 };
    let slot_z = if fine { 900 * UM } else { 1_150_000 };
    match (entry, fine) {
        (EntryOrientation::Horizontal, true) => Defaults {
            body_length,
            body_depth: 5_400_000,
            body_height: 2_000_000,
            slot_z,
            engagement,
            land_width,
            land_length,
            tab_land_width: 1_800_000,
            tab_land_length: 2_200_000,
        },
        (EntryOrientation::Horizontal, false) => Defaults {
            body_length,
            body_depth: 6_200_000,
            body_height: 2_600_000,
            slot_z,
            engagement,
            land_width,
            land_length,
            tab_land_width: 2_000_000,
            tab_land_length: 2_600_000,
        },
        (EntryOrientation::Vertical, true) => Defaults {
            body_length,
            body_depth: 3_800_000,
            body_height: 4_200_000,
            slot_z,
            engagement,
            land_width,
            land_length,
            tab_land_width: 1_600_000,
            tab_land_length: 2_000_000,
        },
        (EntryOrientation::Vertical, false) => Defaults {
            body_length,
            body_depth: 4_400_000,
            body_height: 5_200_000,
            slot_z,
            engagement,
            land_width,
            land_length,
            tab_land_width: 1_800_000,
            tab_land_length: 2_400_000,
        },
    }
}

struct Dims {
    positions: i64,
    pitch: i64,
    contact_side: ContactSide,
    entry: EntryOrientation,
    body_length: i64,
    body_depth: i64,
    body_height: i64,
    slot_z: i64,
    engagement: i64,
    land_width: i64,
    land_length: i64,
    tab_land_width: i64,
    tab_land_length: i64,
}

impl Dims {
    fn y_front(&self) -> i64 {
        -half(self.body_depth)
    }

    fn y_rear(&self) -> i64 {
        half(self.body_depth)
    }

    fn slot_width(&self) -> i64 {
        let nominal = (self.positions + 1) * self.pitch + 100 * UM;
        nominal.min(self.body_length - 2_400_000)
    }

    fn slot_height(&self) -> i64 {
        let base = if self.pitch <= FINE_PITCH_MAX_NM {
            700 * UM
        } else {
            800 * UM
        };
        base.min(self.body_height - 800 * UM)
    }

    fn slot_bottom(&self) -> i64 {
        self.slot_z - half(self.slot_height())
    }

    fn slot_top(&self) -> i64 {
        self.slot_z + half(self.slot_height())
    }

    fn slot_depth(&self) -> i64 {
        match self.entry {
            EntryOrientation::Horizontal => {
                (self.engagement + 400 * UM).min(self.body_depth - 2 * MM)
            }
            EntryOrientation::Vertical => {
                (self.engagement + 400 * UM).min(self.body_height - 1_200_000)
            }
        }
    }

    fn actuator_width(&self) -> i64 {
        (self.slot_width() + MM).min(self.body_length - 1_400_000)
    }

    fn actuator_y0(&self) -> i64 {
        self.y_front() + self.slot_depth() + 200 * UM
    }

    fn actuator_y1(&self) -> i64 {
        self.y_rear() - 200 * UM
    }

    fn actuator_z0(&self) -> i64 {
        self.slot_top() + 100 * UM
    }

    fn actuator_height_vertical(&self) -> i64 {
        (1_100_000).min(self.body_height / 3)
    }

    fn lead_width(&self) -> i64 {
        share(self.pitch, 44, 100)
            .min(self.land_width - 40 * UM)
            .max(80 * UM)
    }

    fn signal_pad_y(&self) -> i64 {
        self.y_rear() + half(self.land_length) - 200 * UM
    }

    fn lead_tip_y(&self) -> i64 {
        self.y_rear() + self.land_length - 400 * UM
    }

    fn lead_contact_y(&self) -> i64 {
        half(self.y_rear() + self.lead_tip_y())
    }

    fn contact_z_horizontal(&self) -> i64 {
        match self.contact_side {
            ContactSide::Bottom => self.slot_bottom() + half(LEAD_THICKNESS_NM),
            ContactSide::Top => self.slot_top() - half(LEAD_THICKNESS_NM),
            ContactSide::Dual => self.slot_z,
        }
    }

    fn contact_front_y_horizontal(&self) -> i64 {
        self.y_front() + 500 * UM
    }

    fn contact_y_vertical(&self) -> i64 {
        match self.contact_side {
            ContactSide::Bottom => half(VERTICAL_SLOT_THICKNESS_NM) - half(LEAD_THICKNESS_NM),
            ContactSide::Top => -half(VERTICAL_SLOT_THICKNESS_NM) + half(LEAD_THICKNESS_NM),
            ContactSide::Dual => 0,
        }
    }

    fn tab_x(&self) -> i64 {
        half(self.body_length) - half(self.tab_land_width)
    }

    fn tab_pad_y(&self) -> i64 {
        match self.entry {
            EntryOrientation::Horizontal => self.y_front() + half(self.tab_land_length) + 200 * UM,
            EntryOrientation::Vertical => 0,
        }
    }

    fn tab_model_y(&self) -> [i64; 2] {
        match self.entry {
            EntryOrientation::Horizontal => {
                let y0 =
                    (self.tab_pad_y() - half(self.tab_land_length)).max(self.y_front() + 150 * UM);
                let y1 =
                    (self.tab_pad_y() + half(self.tab_land_length)).min(self.y_rear() - 150 * UM);
                [y0, y1]
            }
            EntryOrientation::Vertical => {
                let h = half(self.tab_land_length).min(half(self.body_depth) - 200 * UM);
                [-h, h]
            }
        }
    }

    fn tab_height(&self) -> i64 {
        match self.entry {
            EntryOrientation::Horizontal => {
                share(self.body_height, 3, 5).min(self.body_height - 400 * UM)
            }
            EntryOrientation::Vertical => share(self.body_height, 2, 5)
                .min(self.body_height - self.actuator_height_vertical() - 400 * UM),
        }
    }

    fn body(&self) -> Box2 {
        Box2 {
            min: [-half(self.body_length), self.y_front()],
            max: [half(self.body_length), self.y_rear()],
        }
    }

    fn envelope_nm(&self) -> [i64; 3] {
        let max_x = half(self.body_length).max(self.tab_x() + half(self.tab_land_width));
        let max_y = self.y_front().abs().max(self.lead_tip_y().abs());
        [2 * max_x, 2 * max_y, self.body_height]
    }
}

fn dims(args: &Args<'_>) -> Result<Dims, Vec<Problem>> {
    let one = |p: Problem| vec![p];
    let int = |k: &str| args.int(k).map_err(one);
    let contact_side = match args.text("contact_side").map_err(one)? {
        "top" => ContactSide::Top,
        "dual" => ContactSide::Dual,
        _ => ContactSide::Bottom,
    };
    let entry = match args.text("entry").map_err(one)? {
        "vertical" => EntryOrientation::Vertical,
        _ => EntryOrientation::Horizontal,
    };
    let d = Dims {
        positions: int("positions")?,
        pitch: int("pitch")?,
        contact_side,
        entry,
        body_length: int("body_length")?,
        body_depth: int("body_depth")?,
        body_height: int("body_height")?,
        slot_z: int("slot_z")?,
        engagement: int("engagement")?,
        land_width: int("land_width")?,
        land_length: int("land_length")?,
        tab_land_width: int("tab_land_width")?,
        tab_land_length: int("tab_land_length")?,
    };
    let mut problems = Vec::new();
    let mut refuse = |field: &str, message: String| {
        problems.push(problem("param.inconsistent", field, message));
    };
    if d.land_width >= d.pitch {
        refuse(
            "land_width",
            format!(
                "Signal land width {} mm must be smaller than pitch {} mm.",
                mm(d.land_width),
                mm(d.pitch)
            ),
        );
    }
    let min_slot_width = (d.positions - 1) * d.pitch + d.land_width + 400 * UM;
    if d.body_length < min_slot_width + 2 * d.tab_land_width {
        refuse(
            "body_length",
            format!(
                "Housing length {} mm is too short for {} contacts at {} mm pitch and retention tabs.",
                mm(d.body_length),
                d.positions,
                mm(d.pitch)
            ),
        );
    }
    if d.slot_width() < min_slot_width {
        refuse(
            "body_length",
            format!(
                "Housing length {} mm leaves insufficient room for the FFC slot.",
                mm(d.body_length)
            ),
        );
    }
    match d.entry {
        EntryOrientation::Horizontal => {
            if d.slot_bottom() < STANDOFF_NM + 150 * UM || d.slot_top() + 300 * UM > d.body_height {
                refuse(
                    "slot_z",
                    format!(
                        "Slot centre height {} mm does not fit inside a {} mm housing.",
                        mm(d.slot_z),
                        mm(d.body_height)
                    ),
                );
            }
            if d.engagement + 1_600_000 > d.body_depth {
                refuse(
                    "engagement",
                    format!(
                        "Insertion depth {} mm exceeds available depth in a {} mm housing.",
                        mm(d.engagement),
                        mm(d.body_depth)
                    ),
                );
            }
            if d.actuator_y1() - d.actuator_y0() < 600 * UM {
                refuse(
                    "body_depth",
                    format!(
                        "Housing depth {} mm leaves insufficient space behind the slot for the flip-lock actuator.",
                        mm(d.body_depth)
                    ),
                );
            }
        }
        EntryOrientation::Vertical => {
            if d.engagement + 1_200_000 > d.body_height {
                refuse(
                    "engagement",
                    format!(
                        "Insertion depth {} mm exceeds available depth in a {} mm vertical housing.",
                        mm(d.engagement),
                        mm(d.body_height)
                    ),
                );
            }
            if d.body_depth < VERTICAL_SLOT_THICKNESS_NM + 1_600_000 {
                refuse(
                    "body_depth",
                    format!(
                        "Vertical housing depth {} mm is too thin for the slot and locking slider.",
                        mm(d.body_depth)
                    ),
                );
            }
        }
    }
    let [ty0, ty1] = d.tab_model_y();
    if ty1 - ty0 < 500 * UM {
        refuse(
            "tab_land_length",
            "Retention tab length does not fit inside the housing depth.".into(),
        );
    }
    if problems.is_empty() {
        Ok(d)
    } else {
        Err(problems)
    }
}

fn pads(d: &Dims) -> Vec<Pad> {
    let pad_y = d.signal_pad_y();
    let mut pads: Vec<Pad> = (0..d.positions)
        .map(|k| {
            let key = (k + 1).to_string();
            Pad {
                terminal: key.clone(),
                key,
                shape: PadShape::Rect {
                    size: [d.land_width, d.land_length],
                },
                at: [centred(k, d.positions, d.pitch), pad_y],
                rot_mdeg: 0,
                side: Side::Top,
                hole: None,
                mask: Opening::Default,
                paste: Opening::Default,
                number: None,
                kind: None,
            }
        })
        .collect();
    let tab_x = d.tab_x();
    let tab_y = d.tab_pad_y();
    for (key, sign) in [("MP1", -1), ("MP2", 1)] {
        pads.push(Pad {
            key: key.into(),
            terminal: String::new(),
            shape: PadShape::Rect {
                size: [d.tab_land_width, d.tab_land_length],
            },
            at: [sign * tab_x, tab_y],
            rot_mdeg: 0,
            side: Side::Top,
            hole: None,
            mask: Opening::Default,
            paste: Opening::Default,
            number: None,
            kind: Some(PadKind::Mechanical),
        });
    }
    pads
}

fn symbol(positions: i64) -> Symbol {
    let module = draw::MODULE_NM;
    let mut d = Drawing::default();
    let bottom = -positions * module;
    d.shape(
        Primitive::Rect {
            min: [-module, bottom],
            max: [module, module],
        },
        draw::STROKE_NM,
        Fill::Body,
    );
    d.labels(module, bottom);
    for k in 0..positions {
        let number = (k + 1).to_string();
        let digits = i64::try_from(number.len()).unwrap_or(i64::MAX);
        let need = digits * PIN_NUMBER_ADVANCE_NM + 2 * PIN_NUMBER_CLEARANCE_NM;
        let length = if need > module {
            (need + module - 1) / module * module
        } else {
            module
        };
        d.pins.push(SymbolPin {
            terminal: number,
            at: [-module - length, -k * module],
            length_nm: length,
            rot_mdeg: RIGHT,
            show_name: true,
            show_number: true,
        });
    }
    Symbol {
        units: vec![d.unit("A")],
    }
}

mod parts {
    include!(concat!(env!("OUT_DIR"), "/parts.rs"));
}

fn model(d: &Dims) -> v1::Model {
    let mut values = v1::Params::new();
    let mut set = |name: &str, v: i64| {
        values.insert(name.into(), ParamValue::Int(v));
    };
    let [tab_y0, tab_y1] = d.tab_model_y();
    set("pins", d.positions);
    set("pitch", d.pitch);
    set("body_length", d.body_length);
    set("body_depth", d.body_depth);
    set("body_height", d.body_height);
    set("standoff", STANDOFF_NM);
    set("slot_width", d.slot_width());
    set("slot_depth", d.slot_depth());
    set("actuator_width", d.actuator_width());
    set("lead_width", d.lead_width());
    set("lead_thickness", LEAD_THICKNESS_NM);
    set("lead_tip_y", d.lead_tip_y());
    set("tab_x", d.tab_x());
    set("tab_width", d.tab_land_width);
    set("tab_y0", tab_y0);
    set("tab_y1", tab_y1);
    set("tab_height", d.tab_height());
    set("tab_thickness", TAB_THICKNESS_NM);
    let asset = match d.entry {
        EntryOrientation::Horizontal => {
            set("slot_bottom", d.slot_bottom());
            set("slot_top", d.slot_top());
            set("actuator_y0", d.actuator_y0());
            set("actuator_y1", d.actuator_y1());
            set("actuator_z0", d.actuator_z0());
            set("contact_z", d.contact_z_horizontal());
            set("contact_front_y", d.contact_front_y_horizontal());
            parts::FFC_ZIF_HORIZONTAL
        }
        EntryOrientation::Vertical => {
            set("slot_thickness", VERTICAL_SLOT_THICKNESS_NM);
            set("actuator_height", d.actuator_height_vertical());
            set("contact_y", d.contact_y_vertical());
            parts::FFC_ZIF_VERTICAL
        }
    };
    v1::Model::PartFile {
        asset: asset.into(),
        values,
    }
}

fn mating_port(d: &Dims) -> Result<v1::MatingPort, Vec<Problem>> {
    let positions = u32::try_from(d.positions).map_err(|_| {
        vec![problem(
            "param.out_of_range",
            "positions",
            "Position count is out of range.".into(),
        )]
    })?;
    let (frame, contact_y, contact_z, keepout) = match d.entry {
        EntryOrientation::Horizontal => (
            ports::frame([0, d.y_front(), d.slot_z], ports::NEG_Y, ports::POS_X),
            d.y_front() + half(d.engagement),
            d.contact_z_horizontal(),
            ports::keepout(
                [d.slot_width(), d.slot_height() + 800 * UM],
                100 * UM,
                d.engagement + 4 * MM,
            ),
        ),
        EntryOrientation::Vertical => (
            ports::frame([0, 0, d.body_height], ports::POS_Z, ports::POS_X),
            d.contact_y_vertical(),
            d.body_height - half(d.engagement),
            ports::keepout(
                [d.slot_width(), d.body_depth],
                100 * UM,
                d.engagement + 4 * MM,
            ),
        ),
    };
    let mut contacts = Vec::with_capacity(positions as usize);
    for k in 0..d.positions {
        let index = u32::try_from(k + 1).map_err(|_| {
            vec![problem(
                "param.out_of_range",
                "positions",
                "Contact index overflow.".into(),
            )]
        })?;
        contacts.push(ports::contact_on_side(
            index,
            index.to_string(),
            [centred(k, d.positions, d.pitch), contact_y, contact_z],
            d.contact_side,
        ));
    }
    Ok(ports::ffc_zif(FfcZifSpec {
        name: String::from("ffc_slot"),
        frame,
        pitch_nm: d.pitch,
        positions,
        contact_side: d.contact_side,
        cable_thickness_min_nm: CABLE_THICKNESS_MIN_NM,
        cable_thickness_max_nm: CABLE_THICKNESS_MAX_NM,
        entry: d.entry,
        engagement_nm: d.engagement,
        keepout: Some(keepout),
        contacts,
    }))
}

fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
    let description = description_with(Vec::new());
    let args = checked(&description, &request.params)?;
    let mask_expansion = args.int(v1::BOARD_MASK_EXPANSION).map_err(|p| vec![p])?;
    let d = dims(&args)?;
    let pads = pads(&d);
    let body = d.body();
    let courtyard = land::courtyard(&pads, Some(body)).unwrap_or_default();
    let top = courtyard.iter().map(|p| p[1]).max().unwrap_or(body.max[1]);
    let mut silk = land::silk_outline(&pads, body, mask_expansion);
    silk.push(land::silk_designator(body, top));
    silk.push(Graphic {
        key: "pin1".into(),
        shape: Primitive::Circle {
            center: [
                centred(0, d.positions, d.pitch),
                d.signal_pad_y()
                    + half(d.land_length)
                    + mask_expansion.max(0)
                    + land::SILK_PAD_CLEARANCE_NM
                    + 2 * PIN_ONE_DOT_RADIUS_NM,
            ],
            radius_nm: PIN_ONE_DOT_RADIUS_NM,
        },
        stroke_nm: 0,
        fill: Fill::Solid,
    });
    let keys: Vec<String> = (1..=d.positions).map(|k| k.to_string()).collect();
    let contact_y = d.lead_contact_y();
    let leads: Vec<Lead> = pads
        .iter()
        .filter(|p| p.kind.is_none())
        .map(|p| Lead {
            key: p.key.clone(),
            contact: [p.at[0], contact_y, 0],
        })
        .collect();
    let terminals: Vec<Terminal> = (1..=d.positions)
        .map(|k| Terminal {
            key: k.to_string(),
            name: k.to_string(),
            direction: Direction::Passive,
            alternates: Vec::new(),
            drive: None,
            unconnected: None,
        })
        .collect();
    let ports = vec![mating_port(&d)?];
    ports::validate_ports(&ports, &terminals)?;
    let package = Package {
        ports,
        terminals: keys.clone(),
        geometry: PackageGeometry {
            envelope_nm: d.envelope_nm(),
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
    let entry_label = match d.entry {
        EntryOrientation::Horizontal => "horizontal",
        EntryOrientation::Vertical => "vertical",
    };
    let side_label = match d.contact_side {
        ContactSide::Bottom => "bottom-contact",
        ContactSide::Top => "top-contact",
        ContactSide::Dual => "dual-contact",
    };
    let name = format!(
        "FFC/FPC ZIF {}p {} mm {entry_label} {side_label}",
        d.positions,
        mm(d.pitch)
    );
    Ok(Generation {
        orderable: Vec::new(),
        marking: None,
        component: component_part.then(|| Component {
            ties: Default::default(),
            assembly: Default::default(),
            terminals,
            prefix: "J".into(),
            name,
            fields: Vec::new(),
        }),
        symbol: component_part.then(|| symbol(d.positions)),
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
            "Signal lands follow the pitch and entry defaults; retention tabs are mechanical pads (PadKind::Mechanical) with no electrical terminal. Internal slot and actuator geometry are estimated."
                .into(),
        ],
    })
}

fn derive_params(params: &v1::Params) -> v1::Params {
    let mut out = v1::Params::new();
    let int = |key: &str| ux::int(params, key).filter(|v| (1..=READ_LIMIT_NM).contains(v));
    let (Some(positions), Some(pitch)) = (int("positions"), int("pitch")) else {
        return out;
    };
    let positions = ux::clamp(positions, MIN_POSITIONS, MAX_POSITIONS);
    let pitch = ux::clamp(pitch, MIN_PITCH_NM, MAX_PITCH_NM);
    let entry = match ux::text(params, "entry") {
        Some("vertical") => EntryOrientation::Vertical,
        _ => EntryOrientation::Horizontal,
    };
    let def = derived_defaults(positions, pitch, entry);
    let mut set = |key: &str, v: i64| {
        out.insert(key.into(), ParamValue::Int(v));
    };
    set("body_length", def.body_length);
    set("body_depth", def.body_depth);
    set("body_height", def.body_height);
    set("slot_z", def.slot_z);
    set("engagement", def.engagement);
    set("land_width", def.land_width);
    set("land_length", def.land_length);
    set("tab_land_width", def.tab_land_width);
    set("tab_land_length", def.tab_land_length);
    out
}

impl Generator for FfcZif {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }

    fn derive_params(params: &v1::Params) -> v1::Params {
        derive_params(params)
    }
}

#[cfg(test)]
mod tests;
