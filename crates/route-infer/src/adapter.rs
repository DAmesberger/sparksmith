//! `Project` → [`Board`]: everything the contract v1/v2 rasteriser reads.
//!
//! - Frame: Sparksmith is millimetres, y up; the model frame is integer
//!   nanometres, y down. [`to_nm`] flips y, and [`crate::backend`] flips the
//!   predicted field back.
//! - Layers: top → slot 0, bottom → slot 3, inner `n` → slot `n` (at most
//!   four copper layers; more return `None`).
//! - Planes (contract 2): the stackup's plane layers and the drawn outline of
//!   every copper fill (never its computed copper, which would show where the
//!   target's tracks were cut out).
//! - Rules: net-class track width, clearance and pair width/gap as the
//!   project resolves them; explicit differential pairs from the rules (the
//!   name heuristic fills in the rest). Track widths are never read back
//!   from routed copper.
//! - Pins: each pad's terminal function direction and terminal name.
use std::collections::BTreeMap;

use sparksmith_core::geometry::{Point, Shape as GeoShape};
use sparksmith_core::ids::Id;
use sparksmith_core::instances;
use sparksmith_core::layout::{self, CURVE_SLACK_MM};
use sparksmith_core::model::{CopperLayer, Project};
use sparksmith_core::rules::{ClearanceSide, CopperObject};
use sparksmith_core::units::{Nm as CoreNm, PointNm};

use crate::board::model::{
    self as bm, Board, LayerMask, NO_FOOTPRINT, Nm, PinType, Pt, RulesSource, Shape,
};

/// Copper layer slots of a project, top to bottom: `None` for more than
/// four copper layers (or none).
pub fn layer_slots(project: &Project) -> Option<Vec<(CopperLayer, u8)>> {
    let layers = project.stackup.layers();
    let n = layers.len();
    if n == 0 || n > bm::MAX_LAYERS {
        return None;
    }
    Some(
        layers
            .into_iter()
            .enumerate()
            .map(|(i, l)| {
                let slot = if i == 0 {
                    0
                } else if i + 1 == n {
                    3
                } else {
                    u8::try_from(i).unwrap_or(1).min(2)
                };
                (l, slot)
            })
            .collect(),
    )
}

/// A stored `sparksmith_core::units::Nm` (±2 m, fits `i32`) as model `Nm`.
fn core_nm(nm: CoreNm) -> Nm {
    nm.get().clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as Nm
}

/// Core stored nanometres (y up) → model nanometres (y down), saturating.
fn pt_nm(p: PointNm) -> Pt {
    Pt::new(
        core_nm(p.x_nm),
        p.y_nm
            .get()
            .saturating_neg()
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as Nm,
    )
}

/// Sparksmith millimetres (y up) → model nanometres (y down), saturating.
pub fn to_nm(p: Point) -> Pt {
    Pt::new(len_nm(p[0]), len_nm(-p[1]))
}

/// A length, mm → nm, saturating at the `i32` range (and 0 for non-finite).
pub fn len_nm(mm: f64) -> Nm {
    if !mm.is_finite() {
        return 0;
    }
    let v = (mm * 1e6).round();
    if v >= f64::from(i32::MAX) {
        i32::MAX
    } else if v <= f64::from(i32::MIN) {
        i32::MIN
    } else {
        v as i32
    }
}

fn ring(points: &[Point]) -> Vec<Pt> {
    points.iter().map(|&p| to_nm(p)).collect()
}

fn polygon(points: &[Point]) -> Option<Shape> {
    (points.len() >= 3).then(|| Shape::Polygon {
        rings: vec![ring(points)],
    })
}

/// A geometry shape as a model shape: circles exact, everything else flattened.
fn shape(s: &GeoShape) -> Option<Shape> {
    match s {
        GeoShape::Circle { center, radius } => Some(Shape::Circle {
            c: to_nm(*center),
            r: len_nm(*radius),
        }),
        other => polygon(&other.flatten(CURVE_SLACK_MM)),
    }
}

fn mask(slots: &BTreeMap<CopperLayer, u8>, on: impl Fn(CopperLayer) -> bool) -> LayerMask {
    slots
        .iter()
        .filter(|(l, _)| on(**l))
        .fold(0, |m, (_, s)| m | (1 << s))
}

fn pin_type(d: sparksmith_core::functions::Direction) -> PinType {
    use sparksmith_core::functions::Direction as D;
    match d {
        D::Input => PinType::Input,
        D::Output => PinType::Output,
        D::Bidirectional => PinType::Bidirectional,
        D::Passive => PinType::Passive,
        D::PowerInput => PinType::PowerIn,
        D::PowerOutput => PinType::PowerOut,
    }
}

/// The adapted board and the project ids behind its indices.
pub struct Adapted {
    pub board: Board,
    /// `board.nets[i]` is project net `net_ids[i - 1]` (index 0 = no net).
    pub net_index: BTreeMap<Id, u32>,
    /// Copper layer of each slot.
    pub slot_layer: [Option<CopperLayer>; 4],
}

/// Build the rasteriser's board from `project`; `None` for more than four
/// copper layers. Model net names are unique (`name`, or `name#id` when two
/// nets share a name) so the rasteriser can address every net.
pub fn board_of(project: &Project) -> Option<Adapted> {
    let slots_v = layer_slots(project)?;
    let slots: BTreeMap<CopperLayer, u8> = slots_v.iter().copied().collect();
    let all_layers: Vec<CopperLayer> = slots_v.iter().map(|(l, _)| *l).collect();
    let slot_of = |l: CopperLayer| slots.get(&l).copied();
    let mut b = Board::empty();
    let mut slot_layer = [None; 4];
    for (i, (l, s)) in slots_v.iter().enumerate() {
        b.layer_present |= 1 << s;
        if let Some(n) = b.layer_names.get_mut(usize::from(*s)) {
            *n = l.name();
        }
        if let Some(sl) = slot_layer.get_mut(usize::from(*s)) {
            *sl = Some(*l);
        }
        if project.stackup.copper.get(i).is_some_and(|c| c.plane) {
            b.layer_power |= 1 << s;
        }
    }

    // Outline: outer ring and cutouts (even-odd).
    let solved = project.board();
    let outer = solved.outer.flatten(CURVE_SLACK_MM);
    if outer.len() >= 3 {
        b.outline.push(ring(&outer));
    }
    for c in &solved.cutouts {
        let r = c.outline.flatten(CURVE_SLACK_MM);
        if r.len() >= 3 {
            b.outline.push(ring(&r));
        }
    }

    // Rules: classes, board defaults.
    let rules = &project.rules;
    let mm = |v: Option<f64>| v.filter(|x| x.is_finite() && *x > 0.0).map(len_nm);
    let pos_nm = |v: Option<CoreNm>| v.filter(|x| x.get() > 0).map(core_nm);
    let mut class_index = BTreeMap::new();
    for (i, c) in rules.net_classes.iter().enumerate() {
        let side = ClearanceSide {
            object: CopperObject::Track,
            class: Some(c.id),
        };
        let clearance = match c.clearance_nm {
            Some(v) => pos_nm(Some(v)),
            None => mm(Some(rules.clearance(side, side).value)),
        };
        let track_width = match c.track_width_nm {
            Some(v) => pos_nm(Some(v)),
            None => mm(Some(rules.track_width(Some(c.id)).value)),
        };
        b.classes.push(bm::NetClass {
            name: c.name.clone(),
            clearance,
            track_width,
            diff_pair_width: pos_nm(c.diff_pair_width_nm),
            diff_pair_gap: pos_nm(c.diff_pair_gap_nm),
        });
        class_index.insert(c.id, u16::try_from(i).unwrap_or(u16::MAX));
    }
    let none_side = ClearanceSide {
        object: CopperObject::Track,
        class: None,
    };
    b.default_clearance = mm(Some(rules.clearance(none_side, none_side).value));
    b.default_track_width = mm(Some(rules.track_width(None).value));
    b.rules_source = RulesSource::Project;

    // Nets with unique names.
    let mut net_index = BTreeMap::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for n in project.nets.iter() {
        *seen.entry(n.name.clone()).or_default() += 1;
    }
    for n in project.nets.iter() {
        let name = if seen.get(&n.name).copied().unwrap_or(0) > 1 || n.name.is_empty() {
            format!("{}#{}", n.name, n.id)
        } else {
            n.name.clone()
        };
        let class = rules
            .class_of(n.id, &n.name)
            .and_then(|c| class_index.get(&c).copied());
        net_index.insert(n.id, u32::try_from(b.nets.len()).unwrap_or(u32::MAX));
        b.nets.push(bm::Net { name, class });
    }
    let net_of = |id: Option<Id>| id.and_then(|i| net_index.get(&i).copied()).unwrap_or(0);
    for dp in &rules.diff_pairs {
        if let (Some(&p), Some(&m)) = (net_index.get(&dp.positive), net_index.get(&dp.negative)) {
            b.diff_pairs.push((p, m));
        }
    }

    // Footprints (one per placed instance) and their courtyards.
    let mut fp_index: BTreeMap<Id, u32> = BTreeMap::new();
    for pl in project.placements.iter() {
        let reference = project
            .instance(pl.instance)
            .map(|i| i.designator.clone())
            .unwrap_or_default();
        fp_index.insert(
            pl.instance,
            u32::try_from(b.footprints.len()).unwrap_or(NO_FOOTPRINT),
        );
        b.footprints.push(bm::Footprint {
            reference,
            at: pt_nm(pl.position),
            rotation: pl.rotation_deg() as f32,
            bottom: pl.layer == sparksmith_core::model::Layer::Bottom,
            courtyard: Vec::new(),
        });
    }
    for c in layout::placed_courtyards(project) {
        if let (Some(&fi), Some(s)) = (fp_index.get(&c.instance), shape(&c.shape))
            && let Some(f) = b.footprints.get_mut(fi as usize)
        {
            f.courtyard.push(s);
        }
    }

    // Pads, with pin types from each instance's function resolution.
    let mut resolutions = BTreeMap::new();
    for pad in layout::placed_pads(project) {
        let net = net_of(pad.net);
        let layers = mask(&slots, |l| pad.on_copper(l));
        let shapes = if layers == 0 {
            Vec::new()
        } else {
            shape(&pad.outline()).into_iter().collect()
        };
        let drill = pad.holes().first().and_then(|h| shape(&h.shape));
        let (mut pin, mut function) = (PinType::Unknown, String::new());
        if let (Some(ep), Some(inst)) = (pad.terminal, project.instance(pad.instance)) {
            let res = resolutions
                .entry(pad.instance)
                .or_insert_with(|| instances::function_resolution(&project.library, inst).ok());
            if let Some(a) = res.as_ref().and_then(|r| r.active(ep.terminal)) {
                pin = pin_type(a.direction);
            }
            if let Some(t) = project
                .library
                .component(inst.component)
                .and_then(|c| c.definition.terminal(ep.terminal))
            {
                function = t.name.clone();
            }
        }
        b.pads.push(bm::Pad {
            footprint: fp_index.get(&pad.instance).copied().unwrap_or(NO_FOOTPRINT),
            name: pad.pad.number.clone(),
            net,
            at: to_nm(pad.center()),
            layers,
            shapes,
            drill,
            pin_type: pin,
            pin_function: function,
        });
    }
    // Mounting holes: bare drills.
    for h in &solved.holes {
        b.pads.push(bm::Pad {
            footprint: NO_FOOTPRINT,
            name: String::new(),
            net: 0,
            at: pt_nm(h.at),
            layers: 0,
            shapes: Vec::new(),
            drill: Some(Shape::Circle {
                c: pt_nm(h.at),
                r: core_nm(h.drill_nm) / 2,
            }),
            pin_type: PinType::Unknown,
            pin_function: String::new(),
        });
    }

    // Committed copper.
    for t in project.tracks.iter() {
        let Some(layer) = slot_of(t.layer) else {
            continue;
        };
        b.tracks.push(bm::Track {
            net: net_of(Some(t.net)),
            layer,
            a: pt_nm(t.start),
            b: pt_nm(t.end),
            width: core_nm(t.width_nm),
            arc: false,
        });
    }
    for v in project.vias.iter() {
        b.vias.push(bm::Via {
            net: net_of(Some(v.net)),
            at: pt_nm(v.position),
            diameter: core_nm(v.diameter_nm),
            drill: core_nm(v.drill_nm),
            layers: mask(&slots, |l| v.on(l, &all_layers)),
        });
    }

    // Fills: the drawn outline only (contract 2 planes; `ZoneMode::Outline`).
    for f in project.fills.iter() {
        let (Some(layer), Some(outline)) = (
            slot_of(f.layer),
            polygon(&f.outline.flatten(CURVE_SLACK_MM)),
        ) else {
            continue;
        };
        b.zones.push(bm::Zone {
            net: net_of(f.net),
            layer,
            outline,
            fill: None,
        });
    }

    // Keep-outs: board-level and footprint keep-outs.
    let keepouts = project.keepouts.iter().cloned().chain(
        layout::placed_keepouts(project)
            .into_iter()
            .map(|k| k.keepout),
    );
    for k in keepouts {
        let Some(area) = polygon(&k.outline.flatten(CURVE_SLACK_MM)) else {
            continue;
        };
        b.keepouts.push(bm::Keepout {
            layers: mask(&slots, |l| k.on(l)),
            no_tracks: k.forbid.tracks,
            no_vias: k.forbid.vias,
            no_pour: k.forbid.fills,
            area: vec![area],
        });
    }
    Some(Adapted {
        board: b,
        net_index,
        slot_layer,
    })
}
