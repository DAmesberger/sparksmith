//! Placed 3D bodies against their pads, in board coordinates
//! (`board.body_off_pads`, `project.check_bodies`). Only the bodies the
//! active assembly variant fits are checked.
//!
//! Each lead contact a package stores ([`PackageLead`], model frame) goes
//! to the board the way the 3D view places the body
//! ([`model_to_board`]: model placement, bottom-side half turn, rotation,
//! seating height); each pad goes to the board the way the copper is drawn
//! ([`placement_transform`]). The contact is then read in the footprint
//! frame against the lands of its terminal by the one lead-on-land rule
//! ([`package_fit::land_miss`]), so the 3D path and the 2D path are checked
//! against each other, not against themselves. A package without stored
//! lead contacts is listed, never guessed.
use super::{model_to_board, placed_courtyards, placement_transform, seat_height};
use crate::diagnostics::{Finding, Measured, ObjectRef, Unit};
use crate::geometry::{Bounds, Point, Point3};
use crate::ids::Id;
use crate::instances;
use crate::library::package_fit::{LEAD_OFF_LAND_FRACTION, land_miss};
use crate::library::{FootprintDefinition, PackageDefinition, PackageModel, PadKind};
use crate::model::{Layer, Placement, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The finding a placed body gives when a lead contact misses its land.
pub const BODY_OFF_PADS: &str = crate::diagnostics::FindingCode::BoardBodyOffPads.as_str();

/// One lead contact of a placed body.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PlacedLead {
    /// The package terminal's designation (the pad number).
    pub terminal: String,
    /// The contact on the board, mm (z: height in the board's frame).
    pub at: Point3,
    /// How far it misses the nearest land of its terminal past the rule
    /// (on the land, within the middle half across it), mm; ≤ 0 lands.
    /// `None` when no copper pad lands the terminal.
    pub miss_mm: Option<f64>,
    /// Its distance from the centre of that land, mm.
    pub off_centre_mm: Option<f64>,
}

/// Whether pin 1's lead lands pin 1's pad.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PinOne {
    /// The copper pad nearest pin 1's lead lands pin 1.
    Agrees,
    /// The copper pad nearest pin 1's lead is another terminal's.
    Disagrees { nearest: String },
    /// The package has no terminal 1 with a lead contact and a pad.
    Unknown,
}

/// One placed part's body against its pads.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PlacedBody {
    pub instance: Id,
    pub designator: String,
    /// What the 3D model is (`PackageModel::describe`).
    pub model: String,
    pub layer: Layer,
    pub rotation_deg: f64,
    /// Each lead contact, worst first.
    pub leads: Vec<PlacedLead>,
    /// Leads off their lands (`miss_mm` > 0).
    pub off_pads: usize,
    pub worst_miss_mm: Option<f64>,
    pub worst_off_centre_mm: Option<f64>,
    pub pin_one: PinOne,
    /// The body's box seen from above, on the board, mm.
    pub body: Bounds,
    /// The box of its copper pads on the board, mm.
    pub pads: Option<Bounds>,
    /// The box of its courtyard on the board, mm.
    pub courtyard: Option<Bounds>,
    /// The body's height over its side's board surface, mm.
    pub height_mm: f64,
    /// The lowest lead contact's height over that surface, mm (0 seats).
    pub seat_mm: Option<f64>,
}

/// Every placed body with lead contacts, and the placed parts whose body
/// has none to check.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BodiesReport {
    /// Bodies with lead contacts, in placement order.
    pub parts: Vec<PlacedBody>,
    /// Placed parts with a model but without lead contacts, by designator.
    pub without_leads: Vec<String>,
    /// Placed parts without a 3D model of their own (an envelope box).
    pub envelopes: usize,
}

impl BodiesReport {
    /// Parts with at least one lead off its land.
    pub fn off_pads(&self) -> usize {
        self.parts.iter().filter(|p| p.off_pads > 0).count()
    }
}

fn copper(kind: PadKind) -> bool {
    matches!(kind, PadKind::Smd | PadKind::PlatedThrough)
}

/// The body's corners in the model frame: the part file's evaluated
/// bounds, else the envelope box.
fn model_corners(package: &PackageDefinition) -> [Point3; 8] {
    match &package.model {
        PackageModel::PartFile(part) => {
            let [lo, hi] = part.derived.bounds();
            std::array::from_fn(|i| {
                [
                    if i & 1 == 0 { lo[0] } else { hi[0] },
                    if i & 2 == 0 { lo[1] } else { hi[1] },
                    if i & 4 == 0 { lo[2] } else { hi[2] },
                ]
            })
        }
        _ => package.envelope_corners(),
    }
}

/// One placed body against its footprint's pads, `None` without lead
/// contacts (or a stackup without copper on its side).
pub fn placed_body(
    project: &Project,
    placement: &Placement,
    designator: &str,
    package: &PackageDefinition,
    footprint: &FootprintDefinition,
    courtyard: Option<Bounds>,
) -> Option<PlacedBody> {
    if package.leads.is_empty() {
        return None;
    }
    let to_board = model_to_board(placement, package, &project.stackup).ok()?;
    let pad_frame = placement_transform(placement, &footprint.datum);
    let back = pad_frame.inverse();
    let surface = seat_height(placement, &project.stackup).ok()?;
    let height = |z: f64| (z - surface) * up(placement);
    let designation = |t| {
        package
            .terminal(t)
            .map_or_else(|| t.to_string(), |t| t.designation.clone())
    };
    let pads: Vec<_> = footprint.pads.iter().filter(|p| copper(p.kind)).collect();
    let mut leads = Vec::with_capacity(package.leads.len());
    let mut first = None;
    let pin1_key = if package.leads.iter().any(|l| designation(l.terminal) == "1") {
        "1"
    } else if package
        .leads
        .iter()
        .any(|l| designation(l.terminal) == "A1")
    {
        "A1"
    } else {
        "A1B12"
    };
    let mut pad1_pos: Option<Point> = None;
    for lead in &package.leads {
        let [x, y] = lead.contact.to_mm_f64();
        let at = to_board.apply([x, y, 0.0]);
        let local: Point = back.apply([at[0], at[1]]);
        let o = to_board.apply_vector([x, y, 0.0]);
        let outward = back.apply_vector([o[0], o[1]]);
        let own: Vec<_> = pads
            .iter()
            .filter(|p| p.terminal == Some(lead.terminal))
            .collect();
        let best = own
            .iter()
            .map(|p| (land_miss(p, local, outward), p))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let terminal = designation(lead.terminal);
        if terminal == pin1_key && first.is_none() {
            let nearest = pads.iter().min_by(|a, b| {
                distance(a.position(), local).total_cmp(&distance(b.position(), local))
            });
            first = Some(match (best, nearest) {
                (Some((_, pad1)), Some(n)) if n.terminal == Some(lead.terminal) => {
                    pad1_pos = Some(pad1.position());
                    PinOne::Agrees
                }
                (Some(_), Some(n)) => PinOne::Disagrees {
                    nearest: n.number.clone(),
                },
                _ => PinOne::Unknown,
            });
        }
        leads.push(PlacedLead {
            terminal,
            at,
            miss_mm: best.map(|(m, _)| m),
            off_centre_mm: best.map(|(_, p)| distance(p.position(), local)),
        });
    }
    if first == Some(PinOne::Agrees)
        && let Some(pad1) = pad1_pos
        && let Some(disagree) = marking_pin1_dot_disagreement(
            project, placement, package, &pads, pad1, &to_board, &back,
        )
    {
        first = Some(disagree);
    }
    leads.sort_by(|a, b| {
        b.miss_mm
            .unwrap_or(f64::NEG_INFINITY)
            .total_cmp(&a.miss_mm.unwrap_or(f64::NEG_INFINITY))
    });
    let worst = |f: fn(&PlacedLead) -> Option<f64>| leads.iter().filter_map(f).reduce(f64::max);
    let corners = model_corners(package).map(|c| to_board.apply(c));
    let body = Bounds::of(corners.iter().map(|c| [c[0], c[1]]))?;
    let height_mm = corners.iter().map(|c| height(c[2])).fold(0.0, f64::max);
    let pad_box = pads
        .iter()
        .filter_map(|p| {
            let b = p.bounds();
            Bounds::of(
                [
                    [b.min[0], b.min[1]],
                    [b.max[0], b.min[1]],
                    [b.max[0], b.max[1]],
                    [b.min[0], b.max[1]],
                ]
                .map(|q| pad_frame.apply(q)),
            )
        })
        .reduce(Bounds::union);
    Some(PlacedBody {
        instance: placement.instance,
        designator: designator.to_owned(),
        model: package.model.describe(),
        layer: placement.layer,
        rotation_deg: placement.rotation_deg(),
        off_pads: leads
            .iter()
            .filter(|l| l.miss_mm.is_some_and(|m| m > MISS_EPSILON_MM))
            .count(),
        worst_miss_mm: worst(|l| l.miss_mm),
        worst_off_centre_mm: worst(|l| l.off_centre_mm),
        seat_mm: leads.iter().map(|l| height(l.at[2])).reduce(f64::min),
        leads,
        pin_one: first.unwrap_or(PinOne::Unknown),
        body,
        pads: pad_box,
        courtyard,
        height_mm,
    })
}

/// A miss below a nanometre is on the land (rounding).
const MISS_EPSILON_MM: f64 = 1e-6;

/// +1 on the top, −1 on the bottom: the direction away from the board on
/// the placement's side.
fn up(placement: &Placement) -> f64 {
    match placement.layer {
        Layer::Top => 1.0,
        Layer::Bottom => -1.0,
    }
}

fn distance(a: Point, b: Point) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// If `placement` carries a Pin-1 marking dot (`Anchor::Pin1Corner`) on a
/// planar top surface, verify its quadrant in footprint coordinates agrees with
/// electrical `pad1`. Returns `Some(PinOne::Disagrees { nearest })` if the
/// marking dot sits in the wrong quadrant (e.g. a Y-flip over Pad 5/6 on
/// SOT-23-5/6).
fn marking_pin1_dot_disagreement(
    project: &Project,
    placement: &Placement,
    package: &PackageDefinition,
    pads: &[&crate::library::Pad],
    pad1: Point,
    to_board: &crate::geometry::Transform3,
    back: &crate::geometry::Transform2,
) -> Option<PinOne> {
    use crate::library::marking::{
        self, Anchor, InstanceMarking, LaidElement, MarkingItem, PolarityMark,
    };
    if pads.len() < 2 {
        return None;
    }
    let inst = project.instance(placement.instance)?;
    let fitted = instances::variants::fitted(project, inst);
    let component = project.library.component(fitted.component)?;
    let part = fitted.part.and_then(|p| project.library.part(p));
    let sub_marking;
    let inst_marking = if fitted.substituted {
        sub_marking = InstanceMarking {
            replace: None,
            ..inst.marking.clone()
        };
        &sub_marking
    } else {
        &inst.marking
    };
    let spec = marking::effective(
        inst_marking,
        part.and_then(|p| p.definition.top_mark.as_deref()),
        component.definition.marking.as_deref(),
    )?;
    let laid = instances::marking::layout(project, placement.instance)
        .ok()
        .flatten()?;

    let dot3 = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross3 = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let norm3 = |v: [f64; 3]| -> Option<[f64; 3]> {
        let l = dot3(v, v).sqrt();
        (l.is_finite() && l > 1e-9).then_some([v[0] / l, v[1] / l, v[2] / l])
    };

    for (s, l) in spec.all().zip(laid.all()) {
        let pin1_dot_indices: Vec<usize> = s
            .items
            .iter()
            .filter_map(|item| match *item {
                MarkingItem::Polarity { mark, at } => Some((mark, at)),
                _ => None,
            })
            .enumerate()
            .filter_map(|(idx, (mark, at))| {
                (mark == PolarityMark::Dot && at == Anchor::Pin1Corner).then_some(idx)
            })
            .collect();
        if pin1_dot_indices.is_empty() {
            continue;
        }
        let Some(plane) = marking::surface_plane(&project.library, package, s.area, &s.placement)
        else {
            continue;
        };
        let Some(n) = norm3(plane.normal) else {
            continue;
        };
        let u_proj = [
            plane.u_axis[0] - n[0] * dot3(plane.u_axis, n),
            plane.u_axis[1] - n[1] * dot3(plane.u_axis, n),
            plane.u_axis[2] - n[2] * dot3(plane.u_axis, n),
        ];
        let Some(u) = norm3(u_proj) else {
            continue;
        };
        let v = cross3(n, u);
        let plane_origin = plane.origin();
        // Compare dot and Pad 1 quadrants about the marking plane's own centre
        // in footprint coordinates (invariant under unequal-side lead counts
        // such as SOT-23-5 and SOT-223).
        let center_world = to_board.apply(plane_origin);
        let center_local = back.apply([center_world[0], center_world[1]]);
        let pad1_rel = [pad1[0] - center_local[0], pad1[1] - center_local[1]];

        for (pol_idx, elem) in l
            .elements
            .iter()
            .filter(|e| matches!(e, LaidElement::Polarity { .. }))
            .enumerate()
        {
            if !pin1_dot_indices.contains(&pol_idx) {
                continue;
            }
            let LaidElement::Polarity {
                mark: PolarityMark::Dot,
                origin,
                ..
            } = *elem
            else {
                continue;
            };
            let [cu, cv] = l.placement.apply(origin);
            let dot_model = [
                plane_origin[0] + u[0] * cu + v[0] * cv,
                plane_origin[1] + u[1] * cu + v[1] * cv,
                plane_origin[2] + u[2] * cu + v[2] * cv,
            ];
            let dot_world = to_board.apply(dot_model);
            let dot_local = back.apply([dot_world[0], dot_world[1]]);
            let dot_rel = [
                dot_local[0] - center_local[0],
                dot_local[1] - center_local[1],
            ];
            let x_mismatch = pad1_rel[0].abs() > 1e-3
                && dot_rel[0].abs() > 1e-3
                && pad1_rel[0] * dot_rel[0] < 0.0;
            let y_mismatch = pad1_rel[1].abs() > 1e-3
                && dot_rel[1].abs() > 1e-3
                && pad1_rel[1] * dot_rel[1] < 0.0;
            if x_mismatch || y_mismatch {
                let nearest = pads
                    .iter()
                    .min_by(|a, b| {
                        distance(a.position(), dot_local)
                            .total_cmp(&distance(b.position(), dot_local))
                    })
                    .map(|p| p.number.clone())
                    .unwrap_or_else(|| "marking_dot".into());
                return Some(PinOne::Disagrees { nearest });
            }
        }
    }
    None
}

/// Every placed body of `project` against its pads.
pub fn bodies(project: &Project) -> BodiesReport {
    let mut courtyards: BTreeMap<Id, Bounds> = BTreeMap::new();
    for c in placed_courtyards(project) {
        let b = c.shape.bounds(0.0);
        courtyards
            .entry(c.instance)
            .and_modify(|a| *a = a.union(b))
            .or_insert(b);
    }
    let mut report = BodiesReport::default();
    for placement in &project.placements {
        let Some(instance) = project.instance(placement.instance) else {
            continue;
        };
        // The part the active variant fits: none, or another Part's body
        // on the same lands (docs/assembly-variants.md).
        let fitted = instances::variants::fitted(project, instance);
        if !fitted.populated() {
            continue;
        }
        let Some(physical) = fitted.physical else {
            continue;
        };
        let package = &physical.package.definition;
        // A part of no body has nothing to land.
        if matches!(package.model, PackageModel::NoBody) {
            continue;
        }
        if package.leads.is_empty() && matches!(package.model, PackageModel::Envelope { .. }) {
            report.envelopes += 1;
            continue;
        }
        match placed_body(
            project,
            placement,
            &instance.designator,
            package,
            &physical.footprint.definition,
            courtyards.get(&instance.id).copied(),
        ) {
            Some(body) => report.parts.push(body),
            None => report.without_leads.push(instance.designator.clone()),
        }
    }
    report
}

/// One library footprint whose package's lead contacts miss its lands.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FootprintLeads {
    pub footprint: crate::ids::DefinitionId,
    /// The footprint as the user names it ("footprint ‘SOIC-8’").
    pub name: String,
    /// Each lead-fit finding's message (`package.lead_off_land`,
    /// `package.lead_unseated`, `package.body_below_board`).
    pub messages: Vec<String>,
}

/// What Check bodies reports: every placed body against its pads on the
/// board ([`bodies`]), and the latest revision of every project footprint
/// whose package stores lead contacts against its own lands
/// (`package_fit::placement_findings`, the rule the Fit leads panel and
/// the footprint lint use). Nothing is checked twice by another rule.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BodyCheck {
    pub placed: BodiesReport,
    /// Footprints whose package has lead contacts, checked.
    pub footprints_checked: usize,
    /// The checked footprints with a lead finding.
    pub footprints: Vec<FootprintLeads>,
}

impl BodyCheck {
    /// Whether no body or footprint has a lead finding.
    pub fn clean(&self) -> bool {
        self.placed.off_pads() == 0 && self.footprints.is_empty() && self.flipped() == 0
    }

    /// Placed bodies whose pin 1 lead is not over pad 1.
    fn flipped(&self) -> usize {
        self.placed
            .parts
            .iter()
            .filter(|p| matches!(p.pin_one, PinOne::Disagrees { .. }))
            .count()
    }

    /// The report in plain words: a one-line headline (a toast shows it),
    /// then one line per detail (the Messages log keeps them all).
    pub fn summary(&self) -> String {
        let placed = &self.placed;
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut out = if self.clean() {
            format!(
                "Check bodies: every lead is on its pad ({} placed, {} checked).",
                plural(placed.parts.len(), "body", "bodies"),
                plural(self.footprints_checked, "footprint", "footprints")
            )
        } else {
            let mut head = format!(
                "Check bodies: {} and {} with leads off their pads",
                plural(placed.off_pads(), "placed body", "placed bodies"),
                plural(self.footprints.len(), "footprint", "footprints")
            );
            let flipped = self.flipped();
            if flipped > 0 {
                head.push_str(&format!(
                    "; {} with pin 1 away from pad 1",
                    plural(flipped, "body", "bodies")
                ));
            }
            head.push('.');
            head
        };
        out.push_str(&format!(
            "\nOn the board: {} with lead contacts checked, {} with a lead off its pad.",
            plural(placed.parts.len(), "placed body", "placed bodies"),
            placed.off_pads()
        ));
        for part in placed.parts.iter().filter(|p| p.off_pads > 0) {
            out.push_str(&format!(
                "\n{}: {} off {}, by up to {:.3} mm.",
                part.designator,
                plural(part.off_pads, "lead", "leads"),
                if part.off_pads == 1 {
                    "its pad"
                } else {
                    "their pads"
                },
                part.worst_miss_mm.unwrap_or(0.0)
            ));
        }
        if !placed.without_leads.is_empty() {
            out.push_str(&format!(
                "\nNot checked, no lead contacts: {}.",
                placed.without_leads.join(", ")
            ));
        }
        out.push_str(&format!(
            "\nIn the library: {} checked against the package leads, {} with a lead off its land.",
            plural(self.footprints_checked, "footprint", "footprints"),
            self.footprints.len()
        ));
        for f in &self.footprints {
            out.push_str(&format!(
                "\n{}: {}",
                crate::library::names::capitalised(&f.name),
                f.messages.join(" ")
            ));
        }
        out
    }
}

/// Run Check bodies over `project` ([`BodyCheck`]).
pub fn check(project: &Project) -> BodyCheck {
    let library = &project.library;
    let mut latest: BTreeMap<
        crate::ids::DefinitionId,
        &crate::library::Published<FootprintDefinition>,
    > = BTreeMap::new();
    for footprint in library.footprints.iter() {
        latest
            .entry(footprint.id)
            .and_modify(|f| {
                if footprint.revision > f.revision {
                    *f = footprint;
                }
            })
            .or_insert(footprint);
    }
    let mut out = BodyCheck {
        placed: bodies(project),
        ..BodyCheck::default()
    };
    for (id, footprint) in latest {
        let Some(package) = library.package(footprint.definition.package) else {
            continue;
        };
        let package = &package.definition;
        if package.leads.is_empty() || matches!(package.model, PackageModel::NoBody) {
            continue;
        }
        out.footprints_checked += 1;
        let messages: Vec<String> =
            crate::library::package_fit::placement_findings(package, &footprint.definition, id)
                .into_iter()
                .map(|f| f.message)
                .collect();
        if !messages.is_empty() {
            out.footprints.push(FootprintLeads {
                footprint: id,
                name: library.describe(crate::ids::DefinitionRef {
                    kind: crate::ids::DefinitionKind::Footprint,
                    id,
                    revision: footprint.revision,
                }),
                messages,
            });
        }
    }
    out
}

/// `board.body_off_pads`: one finding per placed part whose body has a
/// lead contact off its land.
pub fn checks(project: &Project) -> Vec<Finding> {
    bodies(project)
        .parts
        .iter()
        .filter(|b| b.off_pads > 0)
        .map(|b| {
            Finding::new(
                crate::diagnostics::FindingCode::BoardBodyOffPads,
                format!(
                    "{}: {} body lead(s) off their pads, by up to {:.3} mm past {} % of the land width (estimate).",
                    b.designator,
                    b.off_pads,
                    b.worst_miss_mm.unwrap_or(0.0),
                    LEAD_OFF_LAND_FRACTION * 100.0
                ),
                vec![ObjectRef::Instance { id: b.instance }],
            )
            .measuring([
                Measured::at_most(b.off_pads as f64, 0.0, Unit::Count, 0.0).of("leads off"),
                Measured::at_most(
                    b.worst_miss_mm.unwrap_or(0.0),
                    0.0,
                    Unit::Mm,
                    super::EPS,
                )
                .of("worst miss"),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Result;
    use crate::diagnostics::Error;
    use crate::geometry::Transform3;
    use crate::layout::tests::{fixture, ids};
    use crate::library::{ModelPlacement, PackageLead};
    use crate::units::PointNm;

    fn missing(what: &str) -> Error {
        Error::Invalid(format!("fixture: {what}"))
    }

    /// A rigid transform's inverse applied to `p`: `Rᵀ (p − t)`.
    fn back(t: &Transform3, p: Point3) -> Point3 {
        let d: Point3 = std::array::from_fn(|i| p[i] - t.translation[i]);
        std::array::from_fn(|i| (0..3).map(|k| t.rotation[k][i] * d[k]).sum())
    }

    /// The demo board with R1's footprint made asymmetric (pad 2 moved off
    /// the axis, so a mirror or a wrong turn shows) and its package's lead
    /// contacts on the pad centres, in the model frame of `model`.
    fn asymmetric(model: &ModelPlacement) -> Result<(Project, Id)> {
        let mut project = fixture()?;
        let (r1, _) = ids()?;
        let instance = project.instance(r1).ok_or_else(|| missing("R1"))?;
        let physical = instances::resolve(&project.library, instance)?
            .physical
            .ok_or_else(|| missing("R1 footprint"))?;
        let (footprint, package) = (physical.footprint.id, physical.package.id);
        for f in project.library.footprints.iter_mut() {
            if f.id == footprint
                && let Some(pad) = f.definition.pads.get_mut(1)
            {
                let [x, _] = pad.position.to_mm_f64();
                pad.position = PointNm::from_mm_f64_rounded([x, 0.7])?;
            }
        }
        let fp = project
            .library
            .footprints
            .iter()
            .find(|f| f.id == footprint)
            .map(|f| f.definition.clone())
            .ok_or_else(|| missing("footprint"))?;
        let frame = model.transform();
        for p in project.library.packages.iter_mut() {
            if p.id != package {
                continue;
            }
            p.definition.placement = *model;
            p.definition.leads = fp
                .pads
                .iter()
                .filter_map(|pad| {
                    let c = crate::library::package_fit::to_datum(&fp.datum, pad.position());
                    Some((pad.terminal?, back(&frame, [c[0], c[1], 0.0])))
                })
                .map(|(terminal, q)| {
                    Ok(PackageLead {
                        terminal,
                        contact: PointNm::from_mm_f64_rounded([q[0], q[1]])?,
                    })
                })
                .collect::<Result<_>>()?;
        }
        Ok((project, r1))
    }

    fn place(project: &mut Project, r1: Id, rotation_deg: f64, layer: Layer) -> Result<()> {
        let placement = project
            .placements
            .iter_mut()
            .find(|p| p.instance == r1)
            .ok_or_else(|| missing("R1 placement"))?;
        placement.rotation_mdeg = crate::units::Angle::from_degrees_f64_rounded(rotation_deg)?;
        placement.layer = layer;
        Ok(())
    }

    fn r1_body(project: &Project) -> Result<PlacedBody> {
        let (r1, _) = ids()?;
        bodies(project)
            .parts
            .into_iter()
            .find(|b| b.instance == r1)
            .ok_or_else(|| missing("R1 body"))
    }

    /// Beta.2 QA BUG-S5-12: the desktop app had no Check bodies. Its one
    /// run reports placed bodies and every library footprint's package
    /// leads; a lead moved off its land shows in both.
    #[test]
    fn check_bodies_reports_placed_bodies_and_library_footprints() -> Result<()> {
        let (mut project, r1) = asymmetric(&ModelPlacement::default())?;
        let clean = check(&project);
        assert!(clean.clean(), "{}", clean.summary());
        assert!(clean.footprints_checked >= 1);
        assert!(clean.placed.parts.iter().any(|b| b.instance == r1));
        assert!(
            clean
                .summary()
                .starts_with("Check bodies: every lead is on its pad"),
            "{}",
            clean.summary()
        );
        let instance = project.instance(r1).ok_or_else(|| missing("R1"))?;
        let package = instances::resolve(&project.library, instance)?
            .physical
            .ok_or_else(|| missing("R1 package"))?
            .package
            .id;
        for p in project.library.packages.iter_mut() {
            if p.id == package
                && let Some(lead) = p.definition.leads.first_mut()
            {
                let [x, y] = lead.contact.to_mm_f64();
                lead.contact = PointNm::from_mm_f64_rounded([x - 3.0, y])?;
            }
        }
        let off = check(&project);
        assert!(!off.clean());
        // R1 and R2 share the package: both placed bodies miss, and the
        // one footprint does.
        let placed = off.placed.off_pads();
        assert!(placed >= 1, "{}", off.summary());
        assert_eq!(off.footprints.len(), 1, "{}", off.summary());
        let summary = off.summary();
        let head = summary.lines().next().unwrap_or_default();
        assert_eq!(
            head,
            format!(
                "Check bodies: {placed} placed bod{} and 1 footprint with leads off their pads.",
                if placed == 1 { "y" } else { "ies" }
            )
        );
        assert!(summary.contains("R1: 1 lead off its pad"), "{summary}");
        assert!(summary.contains("lie off their lands"), "{summary}");
        Ok(())
    }

    /// Top and bottom, every quarter turn and an odd angle, with an
    /// identity and a turned model placement: every lead on its pad's
    /// centre, pin 1 on pad 1, seated on its side's surface.
    #[test]
    fn leads_land_on_their_pads_on_both_sides_at_every_rotation() -> Result<()> {
        for model in [
            ModelPlacement::default(),
            ModelPlacement::from_mm([0.4, -0.3, 0.0], [0.0, 0.0, 90.0])?,
            ModelPlacement::from_mm([0.0, 0.2, 0.0], [0.0, 0.0, 180.0])?,
        ] {
            let (mut project, r1) = asymmetric(&model)?;
            for layer in [Layer::Top, Layer::Bottom] {
                for rotation in [0.0, 90.0, 180.0, 270.0, 33.0] {
                    place(&mut project, r1, rotation, layer)?;
                    let body = r1_body(&project)?;
                    let case = format!("{layer:?} at {rotation}° with {model:?}");
                    assert_eq!(body.off_pads, 0, "{case}: {:?}", body.leads);
                    assert!(body.worst_off_centre_mm.is_some_and(|d| d < 1e-5), "{case}");
                    assert_eq!(body.pin_one, PinOne::Agrees, "{case}");
                    assert!(body.seat_mm.is_some_and(|z| z.abs() < 1e-9), "{case}");
                    assert!(body.height_mm > 0.0, "{case}");
                    assert!(checks(&project).is_empty(), "{case}");
                }
            }
        }
        Ok(())
    }

    /// A body turned half a turn against its pads, or mirrored (a bottom
    /// view read as a top view), is found on both sides, and the board
    /// check names the part.
    #[test]
    fn a_turned_or_mirrored_body_is_found_on_both_sides() -> Result<()> {
        let (mut project, r1) = asymmetric(&ModelPlacement::default())?;
        let turn = |project: &mut Project, t: Transform3| -> Result<()> {
            for p in project.library.packages.iter_mut() {
                for lead in &mut p.definition.leads {
                    let [x, y] = lead.contact.to_mm_f64();
                    let q = t.apply([x, y, 0.0]);
                    lead.contact = PointNm::from_mm_f64_rounded([q[0], q[1]])?;
                }
            }
            Ok(())
        };
        turn(&mut project, Transform3::rot_z(180.0))?;
        for layer in [Layer::Top, Layer::Bottom] {
            for rotation in [0.0, 90.0] {
                place(&mut project, r1, rotation, layer)?;
                let body = r1_body(&project)?;
                assert!(body.off_pads > 0, "{layer:?} {rotation}°");
                assert!(matches!(body.pin_one, PinOne::Disagrees { .. }));
                let findings = checks(&project);
                assert!(
                    findings.iter().any(|f| f.code == BODY_OFF_PADS
                        && f.objects.contains(&ObjectRef::Instance { id: r1 })),
                    "{findings:?}"
                );
            }
        }
        // Undo the turn, then mirror across x instead (y → −y).
        turn(&mut project, Transform3::rot_z(180.0))?;
        turn(&mut project, Transform3::rot_x(180.0))?;
        for layer in [Layer::Top, Layer::Bottom] {
            place(&mut project, r1, 0.0, layer)?;
            assert!(r1_body(&project)?.off_pads > 0, "{layer:?}");
        }
        Ok(())
    }

    /// A Pin-1 marking dot (`Anchor::Pin1Corner`) agrees when it sits in Pad 1's
    /// quadrant (`-x, -y` on SOT-23-5 / asymmetric parts), and `check-bodies`
    /// flags `PinOne::Disagrees` if the dot is shifted into the opposite Y
    /// quadrant (catching Y-flip regressions automatically).
    #[test]
    fn pin_one_marking_dot_quadrant_agrees_with_pad_1_and_catches_y_flip() -> Result<()> {
        use crate::library::marking::{
            Anchor, MarkingItem, MarkingSpec, Placement as MarkPlacement, PolarityMark,
        };
        let (mut project, r1) = asymmetric(&ModelPlacement::default())?;
        // Place pad 1 at (-0.8, -0.7) and pad 2 at (+0.8, +0.7) so pad 1 is
        // cleanly in the (-x, -y) quadrant (like SOT-23-5/6).
        let inst = project.instance(r1).ok_or_else(|| missing("R1"))?.clone();
        let physical = instances::resolve(&project.library, &inst)?
            .physical
            .ok_or_else(|| missing("R1 physical"))?;
        let (fp_id, pkg_id, comp_id) = (
            physical.footprint.id,
            physical.package.id,
            inst.component.id,
        );
        for f in project.library.footprints.iter_mut() {
            if f.id == fp_id {
                f.definition.pads[0].position = PointNm::from_mm_f64_rounded([-0.8, -0.7])?;
                f.definition.pads[1].position = PointNm::from_mm_f64_rounded([0.8, 0.7])?;
            }
        }
        let fp = project
            .library
            .footprints
            .iter()
            .find(|f| f.id == fp_id)
            .map(|f| f.definition.clone())
            .ok_or_else(|| missing("fp"))?;
        for p in project.library.packages.iter_mut() {
            if p.id == pkg_id {
                p.definition.leads = fp
                    .pads
                    .iter()
                    .filter_map(|pad| {
                        let c = crate::library::package_fit::to_datum(&fp.datum, pad.position());
                        Some((pad.terminal?, c))
                    })
                    .map(|(terminal, c)| {
                        Ok(PackageLead {
                            terminal,
                            contact: PointNm::from_mm_f64_rounded(c)?,
                        })
                    })
                    .collect::<Result<_>>()?;
            }
        }
        // Attach a Pin-1 dot marking to the component.
        for c in project.library.components.iter_mut() {
            if c.id == comp_id {
                c.definition.marking = Some(Box::new(MarkingSpec {
                    items: vec![MarkingItem::Polarity {
                        mark: PolarityMark::Dot,
                        at: Anchor::Pin1Corner,
                    }],
                    ..MarkingSpec::default()
                }));
            }
        }
        // Default layout places the dot in (-x, -y) matching Pad 1 on both sides & rotations.
        for layer in [Layer::Top, Layer::Bottom] {
            for rot in [0.0, 90.0, 180.0, 270.0] {
                place(&mut project, r1, rot, layer)?;
                let body = r1_body(&project)?;
                assert_eq!(body.pin_one, PinOne::Agrees, "{layer:?} {rot}°");
            }
        }
        // Sabotage: shift the marking dot into +y (simulating a Y-flip over Pad 2).
        for c in project.library.components.iter_mut() {
            if c.id == comp_id {
                c.definition.marking = Some(Box::new(MarkingSpec {
                    items: vec![MarkingItem::Polarity {
                        mark: PolarityMark::Dot,
                        at: Anchor::Pin1Corner,
                    }],
                    placement: MarkPlacement {
                        offset: PointNm::from_mm_f64_rounded([0.0, 1.4])?,
                        ..MarkPlacement::default()
                    },
                    ..MarkingSpec::default()
                }));
            }
        }
        place(&mut project, r1, 0.0, Layer::Top)?;
        let bad = r1_body(&project)?;
        assert!(
            matches!(bad.pin_one, PinOne::Disagrees { .. }),
            "expected Y-flipped Pin-1 marking dot to disagree, got {:?}",
            bad.pin_one
        );
        Ok(())
    }
}
