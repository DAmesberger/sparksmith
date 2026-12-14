//! The board plan: every flat body of the board (laminate slabs, pad,
//! track, via and fill copper) as pure data, each a prism of 2D loops
//! between two heights: its kind, the document object it comes from, its
//! layer, its z span, its loops and its look.
//!
//! The plan is the one description of the board's flat bodies. The exact
//! native build ([`super::build`]) makes each body from it, adding the
//! parameters and joints that keep the saved model editable without
//! Sparksmith; nothing in the build adds, drops or reshapes a flat body.
//! `cargo xtask board-parity` checks the build against the plan on every
//! example board.
//!
//! The plan reads only the document: no native session, no files, so it
//! builds for the web as the rest of this crate does.
use super::fill::{self, MODEL_CHORD_MM, TILE_MM, Tile};
use super::fit;
use super::{PlacedPad, other, placed_pads, polygon, track_outline, without_nested};
use crate::material::{self, BodyKind, Material};
use crate::pad_outline::{self, Contour, FLATTEN_TOLERANCE_MM};
use crate::{Error, Result};
use sparksmith_core::geometry::Shape;
use sparksmith_core::layout::physical::LandOwner;
use sparksmith_core::library::PadCopper;
use sparksmith_core::model::Fill;
use sparksmith_core::model::board::BoardFeatureId;
use sparksmith_core::model::fill::FilledRegion;
use sparksmith_core::{CopperLayer, Fabrication, Id, Layer, PadId, Point, Project, ViaSpan};

/// How far a built body's box may lie from its plan body's, mm: the
/// kernel bounds a curved face by its tessellation and the plan an arc by
/// its points at a tenth of [`FLATTEN_TOLERANCE_MM`]. Measured on the
/// ESP32-S31 example: 0.2 µm at most (a pad's rounded land).
pub const PARITY_MM: f64 = 1e-3;

/// How far, as a fraction, a built body's volume may lie from its plan
/// body's (exact areas, [`Contour::area`]): the kernel measures curved
/// faces on refined tessellations. Measured on the ESP32-S31 example:
/// 7e-8 at most (a fill tile).
pub const PARITY_VOLUME: f64 = 1e-6;

/// Where a body's loops lie on the board: turned by `angle_deg` about
/// its origin and moved to `origin`, mirrored across its x axis first when
/// `flipped` (a body held on the bottom face, turned over).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub origin: Point,
    pub angle_deg: f64,
    pub flipped: bool,
}

impl Frame {
    /// The board's own frame.
    pub const BOARD: Self = Self {
        origin: [0.0, 0.0],
        angle_deg: 0.0,
        flipped: false,
    };

    /// A point of the body's frame on the board.
    pub fn apply(&self, p: Point) -> Point {
        let q = if self.flipped { [p[0], -p[1]] } else { p };
        let (c, s) = sparksmith_core::geometry::cos_sin(self.angle_deg);
        [
            self.origin[0] + c * q[0] - s * q[1],
            self.origin[1] + s * q[0] + c * q[1],
        ]
    }

    /// A contour of the body's frame on the board.
    pub fn contour(&self, contour: &Contour) -> Contour {
        contour.mapped(|p| self.apply(p), self.flipped)
    }

    /// Rigid 3D placement matrix for an unflipped board-plane frame (z unchanged).
    pub fn place_3d(&self) -> crate::scene::Place {
        let (c, s) = sparksmith_core::geometry::cos_sin(self.angle_deg);
        let sy = if self.flipped { -1.0 } else { 1.0 };
        crate::scene::Place([
            [c, -s * sy, 0.0, self.origin[0]],
            [s, c * sy, 0.0, self.origin[1]],
            [0.0, 0.0, 1.0, 0.0],
        ])
    }
}

/// Which part of a placed pad a body is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadPart {
    /// The land on the pad's own side.
    Land,
    /// A through-hole pad's land on the other side.
    Opposite,
    /// A through-hole pad's land on an inner layer.
    Inner(CopperLayer),
    /// The plated barrel of the pad's hole (0) or of each of its vias.
    Barrel(usize),
}

/// Which part of a board via a body is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViaPart {
    Barrel,
    Ring(CopperLayer),
    /// What fills the bore of a capped via.
    Fill,
}

/// Which slab of the laminate a body is, counted from the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// `dielectrics[index]`, whole.
    Dielectric(usize),
    /// The level of an inner foil at the top of `dielectrics[index]`:
    /// laminate where the layer has no copper.
    Foil { index: usize, layer: CopperLayer },
    /// `dielectrics[index]` below the foil at its top.
    UnderFoil(usize),
}

impl Level {
    /// The dielectric the slab is (part of), counted from the top.
    pub fn dielectric(self) -> usize {
        match self {
            Self::Dielectric(index) | Self::Foil { index, .. } | Self::UnderFoil(index) => index,
        }
    }
}

/// The document object a flat body comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Laminate(Level),
    Pad {
        instance: Id,
        pad: PadId,
        part: PadPart,
    },
    Bridge {
        instance: Id,
        group: sparksmith_core::TieId,
        bridge: sparksmith_core::BridgeId,
    },
    Track(Id),
    Via {
        via: Id,
        part: ViaPart,
    },
    /// A plated mounting hole's copper (the board's physical inventory's
    /// washer and its plating): its ring on one copper layer, or (`None`)
    /// the plated barrel through the laminate.
    Washer {
        hole: BoardFeatureId,
        layer: Option<CopperLayer>,
    },
    Fill {
        fill: Id,
        column: i64,
        row: i64,
        piece: usize,
    },
}

/// One flat body: `loops` (in `frame`, the first the outer boundary, the
/// rest holes and the islands in them, nested even-odd as a sketch takes
/// them) extruded from `z[0]` to `z[1]` (board heights, mm, z = 0 at the
/// laminate's bottom face).
#[derive(Clone, Debug, PartialEq)]
pub struct PlanBody {
    /// The native body's name (a via's bodies are named by its size's
    /// definition, which every via of that size places).
    pub name: String,
    pub kind: BodyKind,
    pub source: Origin,
    pub net: Option<Id>,
    /// All named nets of a tie bridge.
    pub tie_nets: Vec<Id>,
    /// The copper layer the body lies on; `None` for one spanning the
    /// board (a slab, a barrel).
    pub layer: Option<CopperLayer>,
    pub z: [f64; 2],
    pub frame: Frame,
    pub loops: Vec<Contour>,
    /// The physical look the saved body carries.
    pub look: Material,
}

impl PlanBody {
    /// A body of every field but its look, which its kind gives.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        kind: BodyKind,
        source: Origin,
        net: Option<Id>,
        layer: Option<CopperLayer>,
        z: (f64, f64),
        frame: Frame,
        loops: Vec<Contour>,
    ) -> Result<Self> {
        Ok(Self {
            name,
            kind,
            source,
            net,
            tie_nets: Vec::new(),
            layer,
            z: [z.0, z.1],
            frame,
            loops,
            look: look(kind)?,
        })
    }

    /// The loops on the board.
    pub fn board_loops(&self) -> Vec<Contour> {
        self.loops.iter().map(|c| self.frame.contour(c)).collect()
    }

    /// The box round the body, low and high corner.
    pub fn bounds(&self) -> Result<([f64; 3], [f64; 3])> {
        let outer = self
            .loops
            .first()
            .ok_or_else(|| Error::Verification(format!("plan body {} has no loop", self.name)))?;
        let (lo, hi) = self
            .frame
            .contour(outer)
            .bounds(FLATTEN_TOLERANCE_MM / 10.0)?;
        Ok(([lo[0], lo[1], self.z[0]], [hi[0], hi[1], self.z[1]]))
    }

    /// The body's volume, mm³, where its loops say it without a Boolean:
    /// an outer boundary round disjoint holes (every copper body). A
    /// laminate slab's holes may cross (a via ring through a track's cut),
    /// so it states none.
    pub fn volume(&self) -> Option<f64> {
        if self.kind == BodyKind::Substrate {
            return None;
        }
        let (outer, holes) = self.loops.split_first()?;
        let area = outer.area() - holes.iter().map(Contour::area).sum::<f64>();
        Some(area * (self.z[1] - self.z[0]))
    }
}

/// The look a saved body of `kind` carries: the same for every
/// fabrication (only display-only layers take the project's mask and
/// finish).
fn look(kind: BodyKind) -> Result<Material> {
    Ok(material::material(
        kind,
        &Fabrication::default(),
        &crate::stack::Stack::none()?,
    ))
}

/// A copper fill's tiles.
#[derive(Clone, Debug)]
pub struct FillPlan {
    pub fill: Id,
    pub net: Option<Id>,
    pub layer: CopperLayer,
    /// The fill's regions simplified for the model, as the display layers
    /// draw over them.
    pub regions: Vec<FilledRegion>,
    /// Each tile's body and its region.
    pub tiles: Vec<(PlanBody, FilledRegion)>,
}

/// One placed pad's copper: none for a pad without copper.
#[derive(Clone, Debug)]
pub struct PadPlan {
    pub instance: Id,
    pub pad: PadId,
    pub bodies: Vec<PlanBody>,
}

#[derive(Clone, Debug)]
pub struct TrackPlan {
    pub track: Id,
    pub body: PlanBody,
}

/// A board via's barrel and rings, in the via's frame (its centre at the
/// origin).
#[derive(Clone, Debug)]
pub struct ViaPlan {
    pub via: Id,
    pub bodies: Vec<PlanBody>,
}

/// A plated mounting hole's copper, in board coordinates, as a via's is:
/// its plated barrel through the laminate (between the drilled and the
/// finished hole), its washer's ring on each outer layer capping it (to
/// the finished hole) and on each inner layer standing round it (to the
/// drilled hole).
#[derive(Clone, Debug)]
pub struct WasherPlan {
    pub hole: BoardFeatureId,
    pub bodies: Vec<PlanBody>,
}

/// The board's flat bodies, grouped by the objects they come from in the
/// order the native build makes them.
#[derive(Clone, Debug)]
pub struct BoardPlan {
    pub bridges: Vec<PlanBody>,
    pub fills: Vec<FillPlan>,
    /// One per placed pad, in [`sparksmith_core::layout::placed_pads`] order.
    pub pads: Vec<PadPlan>,
    pub tracks: Vec<TrackPlan>,
    pub vias: Vec<ViaPlan>,
    pub washers: Vec<WasherPlan>,
    /// The slabs, top down.
    pub laminate: Vec<PlanBody>,
}

impl BoardPlan {
    /// Every body: each fill tile, pad, track and via body, then the slabs.
    pub fn bodies(&self) -> impl Iterator<Item = &PlanBody> {
        self.fills
            .iter()
            .flat_map(|f| f.tiles.iter().map(|(body, _)| body))
            .chain(self.pads.iter().flat_map(|p| &p.bodies))
            .chain(&self.bridges)
            .chain(self.tracks.iter().map(|t| &t.body))
            .chain(self.vias.iter().flat_map(|v| &v.bodies))
            .chain(self.washers.iter().flat_map(|w| &w.bodies))
            .chain(&self.laminate)
    }

    /// The copper on `layer`: each fill tile, pad land, track and via ring
    /// lying on it (barrels span the board and lie on none). The one
    /// answer to what copper a layer holds and where: Layout draws these
    /// bodies' loops, the 3D view meshes them, the exact build builds
    /// them, and the laminate's foil level is cut by them.
    pub fn layer_copper(&self, layer: CopperLayer) -> impl Iterator<Item = &PlanBody> {
        self.bodies()
            .filter(move |b| b.layer == Some(layer) && b.kind != BodyKind::Substrate)
    }
}

/// The plan of `project`'s board. Refused (as the build refuses it) when
/// the document does not validate, a via is blind or buried, a pad with
/// copper has no outline or a track has no length.
pub fn of(project: &Project) -> Result<BoardPlan> {
    sparksmith_core::validate::project(project).map_err(|e| Error::Invalid(e.to_string()))?;
    project
        .stackup
        .check()
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let pads = placed_pads(project)?;
    of_pads(project, &pads, &mut Memo::default())
}

/// The fills' plans made before, by a digest of each fill's stored copper
/// and heights: a fill's tiles depend on nothing else, so [`of_pads`]
/// takes an unchanged fill's from here instead of simplifying and tiling
/// its copper again, and leaves here the ones it used.
#[derive(Clone, Default)]
pub struct Memo {
    fills: std::collections::HashMap<u64, FillPlan>,
}

/// [`of`] for the board's placed pads, taking unchanged fills from `memo`.
pub(super) fn of_pads(
    project: &Project,
    pads: &[PlacedPad<'_>],
    memo: &mut Memo,
) -> Result<BoardPlan> {
    if project
        .vias
        .iter()
        .any(|v| !matches!(v.span, ViaSpan::Through))
    {
        return Err(Error::Invalid(
            "blind and buried vias are not built in the native model yet".into(),
        ));
    }
    let mut plan = of_pads_copper(project, pads, memo)?;
    plan.laminate = laminate(project, pads, &plan)?;
    Ok(plan)
}

/// The board's copper alone: [`of`] without the laminate (its
/// [`BoardPlan::laminate`] empty), taking unchanged fills from `memo`.
/// Layout draws this, so what it shows on a copper layer is
/// [`BoardPlan::layer_copper`], the bodies the 3D view meshes and the
/// exact build builds.
pub fn copper(project: &Project, memo: &mut Memo) -> Result<BoardPlan> {
    sparksmith_core::validate::project(project).map_err(|e| Error::Invalid(e.to_string()))?;
    project
        .stackup
        .check()
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let pads = placed_pads(project)?;
    of_pads_copper(project, &pads, memo)
}

/// [`copper`] for the board's placed pads.
fn of_pads_copper(project: &Project, pads: &[PlacedPad<'_>], memo: &mut Memo) -> Result<BoardPlan> {
    Ok(BoardPlan {
        fills: fills(project, memo)?,
        pads: pads
            .iter()
            .map(|pad| pad_plan(project, pad))
            .collect::<Result<_>>()?,
        tracks: tracks(project)?,
        bridges: bridges(project)?,
        vias: vias(project)?,
        washers: washers(project)?,
        laminate: Vec::new(),
    })
}

/// Each bridge sits in the placement frame, so the native joint keeps it
/// attached when the part moves or the board thickness changes.
fn bridges(project: &Project) -> Result<Vec<PlanBody>> {
    sparksmith_core::layout::placed_bridges(project)
        .into_iter()
        .map(|b| {
            let place = project
                .placement_of(b.instance)
                .ok_or_else(|| Error::Verification("Missing tie placement.".into()))?;
            let frame = Frame {
                origin: place.position.to_mm_f64(),
                angle_deg: place.rotation_deg(),
                flipped: b.layer == CopperLayer::Bottom,
            };
            let to_local = sparksmith_core::geometry::Transform2 {
                translate: frame.origin,
                rotation_deg: frame.angle_deg,
                mirror: frame.flipped,
            }
            .inverse();
            let contour = Contour::Outline(b.outline).mapped(|p| to_local.apply(p), frame.flipped);
            let mut body = PlanBody::new(
                format!("bridge_{}_{}", b.instance, b.bridge),
                BodyKind::CopperTrack,
                Origin::Bridge {
                    instance: b.instance,
                    group: b.group,
                    bridge: b.bridge,
                },
                None,
                Some(b.layer),
                span(project, b.layer)?,
                frame,
                vec![contour],
            )?;
            body.tie_nets = b.nets;
            Ok(body)
        })
        .collect()
}

/// Each washer of the board's physical inventory
/// ([`sparksmith_core::layout::physical::washers`]): the plated barrel of
/// its mounting hole, which the drill inventory plates, and a ring on
/// every copper layer round it ([`WasherPlan`]).
fn washers(project: &Project) -> Result<Vec<WasherPlan>> {
    let wall_mm = super::barrel_wall_mm(project)?;
    // Each washer's outline, by its hole.
    let rings: std::collections::BTreeMap<BoardFeatureId, (Point, f64)> =
        sparksmith_core::layout::physical::washers(project)
            .into_iter()
            .filter_map(|land| match (land.owner, land.outline) {
                (LandOwner::Washer { hole }, Shape::Circle { center, radius }) => {
                    Some((hole, (center, radius)))
                }
                _ => None,
            })
            .collect();
    let layers = project.stackup.layers();
    project
        .board()
        .holes
        .iter()
        .filter(|h| h.plated && h.drill_nm.to_mm_f64() > 0.0)
        .map(|h| {
            let (hole, center) = (h.id, h.at.to_mm_f64());
            let drill = h.drill_nm.to_mm_f64();
            let bore = drill / 2.0;
            let drilled = pad_outline::plated_drill_radius(drill, wall_mm);
            let circle = |radius| Contour::Circle { center, radius };
            let mut bodies = vec![PlanBody::new(
                format!("washer_{}_barrel", hole.0),
                BodyKind::PadCopper,
                Origin::Washer { hole, layer: None },
                None,
                None,
                (0.0, board_thickness(project)),
                Frame::BOARD,
                vec![circle(drilled), circle(bore)],
            )?];
            if let Some((_, radius)) = rings.get(&hole) {
                for layer in &layers {
                    // Outer rings cap the barrel; inner rings stand round it.
                    let hole_radius = if layer.side().is_some() {
                        bore
                    } else {
                        drilled
                    };
                    bodies.push(PlanBody::new(
                        format!("washer_{}_{}", hole.0, super::layer_slug(*layer)),
                        BodyKind::PadCopper,
                        Origin::Washer {
                            hole,
                            layer: Some(*layer),
                        },
                        None,
                        Some(*layer),
                        span(project, *layer)?,
                        Frame::BOARD,
                        vec![circle(*radius), circle(hole_radius)],
                    )?);
                }
            }
            Ok(WasherPlan { hole, bodies })
        })
        .collect()
}

/// A copper layer's z span.
fn span(project: &Project, layer: CopperLayer) -> Result<(f64, f64)> {
    project
        .stackup
        .copper_span(layer)
        .ok_or_else(|| Error::Invalid(format!("the stackup has no {} layer", layer.name())))
}

/// The laminate's thickness: every dielectric and inner foil.
fn board_thickness(project: &Project) -> f64 {
    project.stackup.laminate_mm()
}

/// What a fill's plan is made from, digested: the fill, its stored
/// copper (every number exactly) and its layer's heights.
fn fill_key(fill: &Fill, z: (f64, f64)) -> u64 {
    let mut h = crate::appearance::ContentHash::new();
    h.write_u64(fill.id);
    crate::appearance::hash_copper_layer(&mut h, fill.layer);
    match fill.net {
        Some(net) => {
            h.write_u8(1);
            h.write_u64(net);
        }
        None => h.write_u8(0),
    }
    h.write_str(&fill.name);
    h.write_f64(z.0);
    h.write_f64(z.1);
    let regions = fill
        .computed
        .as_ref()
        .map(|c| c.regions.as_slice())
        .unwrap_or_default();
    h.write_usize(regions.len());
    for region in regions {
        h.write_usize(region.holes.len());
        for points in std::iter::once(&region.outer).chain(&region.holes) {
            h.write_usize(points.len());
            for p in points {
                h.write_point_exact(p.to_mm_f64());
            }
        }
    }
    h.finish()
}

/// Each fill with copper, one body per tile of its regions
/// ([`fill::tiles`]): an unchanged fill's from `memo`, the others made on
/// every core.
fn fills(project: &Project, memo: &mut Memo) -> Result<Vec<FillPlan>> {
    let built: Vec<(&Fill, u64, (f64, f64))> = fill::with_copper(project)
        .map(|f| {
            let z = span(project, f.layer)?;
            Ok((f, fill_key(f, z), z))
        })
        .collect::<Result<_>>()?;
    let wanted: Vec<&(&Fill, u64, (f64, f64))> = built
        .iter()
        .filter(|(_, key, _)| !memo.fills.contains_key(key))
        .collect();
    let slots: Vec<std::sync::OnceLock<Result<Option<FillPlan>>>> =
        wanted.iter().map(|_| std::sync::OnceLock::new()).collect();
    let indexed: Vec<usize> = (0..wanted.len()).collect();
    super::on_threads(&indexed, |&i| {
        if let (Some((fill, _, z)), Some(slot)) = (wanted.get(i), slots.get(i)) {
            let _ = slot.set(fill_plan(fill, *z));
        }
    });
    let mut made = std::collections::HashMap::new();
    for ((_, key, _), slot) in wanted.iter().zip(slots) {
        let plan = slot
            .into_inner()
            .ok_or_else(|| Error::Verification("a fill was not planned".into()))??;
        made.insert(*key, plan);
    }
    let mut next = Memo::default();
    let mut out = Vec::new();
    for (_, key, _) in &built {
        let plan = match made.remove(key) {
            Some(plan) => plan,
            None => memo.fills.get(key).or_else(|| next.fills.get(key)).cloned(),
        };
        if let Some(plan) = plan {
            next.fills.insert(*key, plan.clone());
            out.push(plan);
        }
    }
    *memo = next;
    Ok(out)
}

/// A fill's plan: its copper simplified for the model and cut in tiles;
/// `None` when no region has a loop.
fn fill_plan(fill: &Fill, z: (f64, f64)) -> Result<Option<FillPlan>> {
    let regions = fill::simplified_regions(fill);
    if regions.iter().all(|r| fill::loops(r).is_empty()) {
        return Ok(None);
    }
    let name = fill::body_name(fill);
    let raw = fill
        .computed
        .as_ref()
        .map(|c| c.regions.as_slice())
        .unwrap_or_default();
    let mut tiles = Vec::new();
    for Tile {
        column,
        row,
        piece,
        region,
    } in fill::tiles(raw, TILE_MM, MODEL_CHORD_MM)
    {
        let contours: Vec<Contour> = fill::loops(&region)
            .into_iter()
            .filter_map(|ring| polygon(&ring))
            .collect();
        if contours.is_empty() {
            continue;
        }
        let body = PlanBody::new(
            format!("{name}_{column}_{row}_{piece}"),
            BodyKind::FillCopper,
            Origin::Fill {
                fill: fill.id,
                column,
                row,
                piece,
            },
            fill.net,
            Some(fill.layer),
            z,
            Frame::BOARD,
            contours,
        )?;
        tiles.push((body, region));
    }
    Ok(Some(FillPlan {
        fill: fill.id,
        net: fill.net,
        layer: fill.layer,
        regions,
        tiles,
    }))
}

/// A placed pad's copper: its land, a through pad's opposite land and
/// its plated barrels, in the frame of the pad's component (at the pad
/// origin, turned with the placement, turned over on the bottom).
fn pad_plan(project: &Project, pad: &PlacedPad<'_>) -> Result<PadPlan> {
    let local = pad.pad();
    let copper = local.kind.copper();
    let instance = pad.placed.instance;
    let mut plan = PadPlan {
        instance,
        pad: local.id,
        bodies: Vec::new(),
    };
    if copper == PadCopper::None {
        return Ok(plan);
    }
    let Some(shape) = pad_outline::shape_contour(&local.shape, 0.0) else {
        return Err(Error::Invalid(format!(
            "{} pad {} has no copper outline",
            pad.designator, local.id
        )));
    };
    let near: CopperLayer = pad.placed.layer.into();
    let far: CopperLayer = other(pad.placed.layer).into();
    let frame = Frame {
        origin: pad.origin,
        angle_deg: pad.placement.rotation_deg(),
        flipped: pad.placed.layer == Layer::Bottom,
    };
    let pp = format!("pad_{}_{}", instance, local.id);
    let net = pad.placed.net;
    let source = |part| Origin::Pad {
        instance,
        pad: local.id,
        part,
    };
    let mut land = vec![pad.local(&shape)];
    land.extend(pad.bores().iter().map(|c| pad.local(c)));
    // A land on every layer the core gives the pad copper on (the copper
    // graph, the checks and the fabrication output ask the same).
    for layer in project.stackup.layers() {
        if !pad.placed.on_copper(layer) {
            continue;
        }
        let (name, part) = if layer == near {
            (pp.clone(), PadPart::Land)
        } else if layer == far {
            (format!("{pp}_opposite"), PadPart::Opposite)
        } else {
            (
                format!("{pp}_land_{}", super::layer_slug(layer)),
                PadPart::Inner(layer),
            )
        };
        plan.bodies.push(PlanBody::new(
            name,
            BodyKind::PadCopper,
            source(part),
            net,
            Some(layer),
            span(project, layer)?,
            frame,
            land.clone(),
        )?);
    }
    for (index, [drill, bore]) in pad.barrels().iter().enumerate() {
        plan.bodies.push(PlanBody::new(
            format!("{pp}_barrel_{index}"),
            BodyKind::PadCopper,
            source(PadPart::Barrel(index)),
            net,
            None,
            (0.0, board_thickness(project)),
            frame,
            vec![pad.local(drill), pad.local(bore)],
        )?);
    }
    Ok(plan)
}

/// Each track's copper: its stadium in the track's frame (from its start,
/// along +x).
fn tracks(project: &Project) -> Result<Vec<TrackPlan>> {
    project
        .tracks
        .iter()
        .map(|track| {
            let start = track.start.to_mm_f64();
            let end = track.end.to_mm_f64();
            let d = [end[0] - start[0], end[1] - start[1]];
            let length = d[0].hypot(d[1]);
            let contour = polygon(&track_outline(
                [0.0, 0.0],
                [length, 0.0],
                track.width_nm.to_mm_f64(),
            ))
            .ok_or_else(|| Error::Invalid(format!("track {} has no length", track.id)))?;
            let frame = Frame {
                origin: start,
                angle_deg: d[1].atan2(d[0]).to_degrees(),
                flipped: track.layer == CopperLayer::Bottom,
            };
            Ok(TrackPlan {
                track: track.id,
                body: PlanBody::new(
                    format!("trace_{}", track.id),
                    BodyKind::CopperTrack,
                    Origin::Track(track.id),
                    Some(track.net),
                    Some(track.layer),
                    span(project, track.layer)?,
                    frame,
                    vec![contour],
                )?,
            })
        })
        .collect()
}

/// Each via's plated barrel and its annular ring on every layer: outer
/// rings cap the barrel; inner rings stand round it, in the circle the
/// laminate's foil level leaves for them. A via without a bore (no drill)
/// has neither barrel nor outer rings. A capped via's bore is filled, and
/// its outer rings are full discs over it.
fn vias(project: &Project) -> Result<Vec<ViaPlan>> {
    let wall_mm = super::barrel_wall_mm(project)?;
    let layers = project.stackup.layers();
    let circle = |radius| Contour::Circle {
        center: [0.0, 0.0],
        radius,
    };
    project
        .vias
        .iter()
        .map(|via| {
            let name = super::via_name(via);
            let capped = !via.fill.is_none();
            let via_drill = via.drill_nm.to_mm_f64();
            let drill = pad_outline::plated_drill_radius(via_drill, wall_mm);
            let bore = via_drill / 2.0;
            let ring = via.diameter_nm.to_mm_f64() / 2.0;
            let frame = Frame {
                origin: via.position.to_mm_f64(),
                ..Frame::BOARD
            };
            let body = |name, part, layer, z, loops| {
                let kind = match part {
                    ViaPart::Fill => BodyKind::ViaFill,
                    ViaPart::Barrel | ViaPart::Ring(_) => BodyKind::ViaCopper,
                };
                PlanBody::new(
                    name,
                    kind,
                    Origin::Via { via: via.id, part },
                    Some(via.net),
                    layer,
                    z,
                    frame,
                    loops,
                )
            };
            let mut bodies = Vec::new();
            // A through barrel spans the laminate; a blind or buried one
            // (in [`copper`] only: the exact build refuses it) its layers.
            let barrel = match via.span {
                ViaSpan::Through => (0.0, board_thickness(project)),
                _ => layers
                    .iter()
                    .filter(|l| via.on(**l, &layers))
                    .filter_map(|l| project.stackup.copper_span(*l))
                    .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), (a, b)| {
                        (lo.min(a), hi.max(b))
                    }),
            };
            if bore > 0.0 && barrel.0 < barrel.1 {
                bodies.push(body(
                    format!("{name}_barrel"),
                    ViaPart::Barrel,
                    None,
                    barrel,
                    vec![circle(drill), circle(bore)],
                )?);
                if capped {
                    bodies.push(body(
                        format!("{name}_fill"),
                        ViaPart::Fill,
                        None,
                        barrel,
                        vec![circle(bore)],
                    )?);
                }
            }
            for layer in layers.iter().filter(|l| via.on(**l, &layers)) {
                if bore <= 0.0 && layer.side().is_some() {
                    continue;
                }
                let outer = layer.side().is_some();
                let hole = if outer { bore } else { drill };
                let mut loops = vec![circle(ring)];
                if !(outer && capped) {
                    loops.push(circle(hole));
                }
                bodies.push(body(
                    format!("{name}_ring_{}", super::layer_slug(*layer)),
                    ViaPart::Ring(*layer),
                    Some(*layer),
                    span(project, *layer)?,
                    loops,
                )?);
            }
            Ok(ViaPlan {
                via: via.id,
                bodies,
            })
        })
        .collect()
}

/// The laminate as the stack it is made of, top down: each dielectric a
/// slab of the board outline with every drill as a hole, and where an
/// inner foil lies at the top of a dielectric, the foil's level a slab of
/// its own whose holes are also that layer's copper (tracks and via rings;
/// inner fills and the copper they touch as one union,
/// [`fill::foil_level`]). A rectangular board's outline is the rectangle
/// of its size; a sketched board's is its solved outline, with its
/// cutouts, slots and mounting holes as holes of every slab
/// ([`crate::board::laminate`]).
fn laminate(
    project: &Project,
    pads: &[PlacedPad<'_>],
    copper: &BoardPlan,
) -> Result<Vec<PlanBody>> {
    let wall_mm = super::barrel_wall_mm(project)?;
    let fills = &copper.fills;
    let stackup = &project.stackup;
    let pad_drills: Vec<Contour> = pads
        .iter()
        .flat_map(|pad| pad.drills().into_iter().map(|d| pad.board(&d)))
        .collect();
    let via_drills = project.vias.iter().map(|via| Contour::Circle {
        center: via.position.to_mm_f64(),
        radius: pad_outline::plated_drill_radius(via.drill_nm.to_mm_f64(), wall_mm),
    });
    let shaped = crate::board::laminate(project).map_err(|e| Error::Invalid(e.to_string()))?;
    let through: Vec<Contour> = shaped
        .as_ref()
        .map(|l| l.through.clone())
        .unwrap_or_default();
    let [bw, bd] = project.board_size.to_mm_f64();
    let outline = match shaped {
        Some(shaped) => shaped.outline,
        None => polygon(&[[0.0, 0.0], [bw, 0.0], [bw, bd], [0.0, bd]])
            .ok_or_else(|| Error::Verification("the board rectangle has no corners".into()))?,
    };
    let mut dielectric = pad_drills.clone();
    dielectric.extend(via_drills);
    dielectric.extend(through.iter().cloned());
    let dielectric = without_nested(dielectric);
    let layers = stackup.layers();
    let mut slabs = Vec::new();
    let mut slab = |level: Level, z: (f64, f64), holes: &[Contour]| {
        let name = if slabs.is_empty() {
            "Substrate".to_owned()
        } else {
            format!("Substrate {}", slabs.len() + 1)
        };
        let mut loops = Vec::with_capacity(holes.len() + 1);
        loops.push(outline.clone());
        loops.extend(holes.iter().cloned());
        let mut body = PlanBody::new(
            name,
            BodyKind::Substrate,
            Origin::Laminate(level),
            None,
            None,
            z,
            Frame::BOARD,
            loops,
        )?;
        // Each slab shows its own dielectric's weave, as the edge band of
        // that dielectric does.
        if let Some(d) = stackup.dielectrics.get(level.dielectric()) {
            body.look.detail = crate::stackup_edge::laminate_detail(d.kind, d.glass);
        }
        slabs.push(body);
        Ok::<(), Error>(())
    };
    for index in 0..stackup.dielectrics.len() {
        let (low, high) = stackup
            .dielectric_span(index)
            .ok_or_else(|| Error::Verification(format!("the stackup has no dielectric {index}")))?;
        let foil = layers
            .iter()
            .copied()
            .find(|l| l.side().is_none() && stackup.index(*l) == Some(index));
        let Some(layer) = foil else {
            slab(Level::Dielectric(index), (low, high), &dielectric)?;
            continue;
        };
        // The layer's copper is the plan's own ([`BoardPlan::layer_copper`]):
        // each body's outer loop (its holes are drills, cut already).
        let outer = |b: &PlanBody| b.loops.first().map(|l| b.frame.contour(l));
        let mut holes = pad_drills.clone();
        holes.extend(through.iter().cloned());
        holes.extend(
            copper
                .layer_copper(layer)
                .filter(|b| b.kind == BodyKind::PadCopper)
                .filter_map(outer),
        );
        let mut level = holes.clone();
        level.extend(
            copper
                .layer_copper(layer)
                .filter(|b| matches!(b.kind, BodyKind::CopperTrack | BodyKind::ViaCopper))
                .filter_map(outer),
        );
        // A via ring or drill inside a wide track's copper is already cut
        // with it; drawn too, it would be an island of laminate.
        let level = match fill::foil_level(project, layer, &holes, fills) {
            Some(level) => level,
            None => without_nested(level),
        };
        // The foil lies on its dielectric: its level (the resin round its
        // copper) above the whole dielectric.
        let foil = span(project, layer)?;
        slab(Level::Foil { index, layer }, foil, &level)?;
        slab(Level::UnderFoil(index), (low, high), &dielectric)?;
    }
    Ok(slabs)
}

/// The document object of a flat body, as the build's sources name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Object {
    Board,
    Hole(BoardFeatureId),
    Bridge(Id, sparksmith_core::TieId, sparksmith_core::BridgeId),
    Pad(Id, PadId),
    Track(Id),
    Via(Id),
    Fill(Id),
}

impl Origin {
    fn object(&self) -> Object {
        match *self {
            Self::Laminate(_) => Object::Board,
            Self::Pad { instance, pad, .. } => Object::Pad(instance, pad),
            Self::Bridge {
                instance,
                group,
                bridge,
            } => Object::Bridge(instance, group, bridge),
            Self::Track(track) => Object::Track(track),
            Self::Via { via, .. } => Object::Via(via),
            Self::Washer { hole, .. } => Object::Hole(hole),
            Self::Fill { fill, .. } => Object::Fill(fill),
        }
    }
}

/// A flat body as compared: kind, object, layer, box and volume (`None`:
/// not compared).
#[derive(Clone, Debug)]
struct Compared {
    kind: BodyKind,
    object: Object,
    layer: Option<CopperLayer>,
    min: [f64; 3],
    max: [f64; 3],
    volume: Option<f64>,
}

impl Compared {
    fn key(&self) -> (BodyKind, Object, Option<CopperLayer>) {
        (self.kind, self.object, self.layer)
    }

    fn measure(&self) -> Measure {
        Measure {
            min: self.min,
            max: self.max,
            volume: self.volume,
        }
    }

    /// How far `built`'s box lies from this one's: its farthest corner
    /// coordinate, mm.
    fn box_off(&self, built: &Self) -> f64 {
        self.min
            .iter()
            .chain(&self.max)
            .zip(built.min.iter().chain(&built.max))
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max)
    }
}

/// The kinds of the board's flat bodies.
const FLAT: [BodyKind; 6] = [
    BodyKind::Substrate,
    BodyKind::PadCopper,
    BodyKind::CopperTrack,
    BodyKind::ViaCopper,
    BodyKind::FillCopper,
    BodyKind::ViaFill,
];

/// Whether `kind` is one of the board's flat bodies, which the plan
/// describes.
pub fn is_flat(kind: BodyKind) -> bool {
    FLAT.contains(&kind)
}

/// The document object a compared body comes from, as a check reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Bridge {
        instance: Id,
        group: sparksmith_core::TieId,
        bridge: sparksmith_core::BridgeId,
    },
    /// The laminate (or a flat body the build ties to no object).
    Board,
    Pad {
        instance: Id,
        pad: PadId,
    },
    Track {
        track: Id,
    },
    Via {
        via: Id,
    },
    Fill {
        fill: Id,
    },
}

impl From<Object> for Source {
    fn from(object: Object) -> Self {
        match object {
            Object::Board | Object::Hole(_) => Self::Board,
            Object::Bridge(instance, group, bridge) => Self::Bridge {
                instance,
                group,
                bridge,
            },
            Object::Pad(instance, pad) => Self::Pad { instance, pad },
            Object::Track(track) => Self::Track { track },
            Object::Via(via) => Self::Via { via },
            Object::Fill(fill) => Self::Fill { fill },
        }
    }
}

/// A body's box (mm) and volume, as compared.
#[derive(Clone, Debug, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct Measure {
    pub min: [f64; 3],
    pub max: [f64; 3],
    /// mm³; `None` where it is not compared (a laminate slab, whose
    /// outline is).
    pub volume: Option<f64>,
}

/// How a built body fits a plan body ([`check`]): its top and bottom
/// faces against the plan's loops, its heights against the plan's, its
/// holes, and its volume as one more sign.
#[derive(Clone, Debug, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct Fit {
    /// The area inside exactly one of the plan's outline and the built
    /// face (the larger of the top and bottom faces'), mm².
    pub area_mm2: f64,
    /// What `area_mm2` may be for the same exact curves, each outline
    /// sampled to [`fit::CHORD_MM`]: their length times both tolerances.
    pub allowed_area_mm2: f64,
    /// The farthest a point of either outline lies from the other (of
    /// both faces), mm; at most [`fit::SEARCH_MM`].
    pub deviation_mm: f64,
    /// Holes in the plan's outline.
    pub planned_holes: usize,
    /// Holes in the built top and bottom faces.
    pub built_holes: [usize; 2],
    /// Bottom and top heights, mm.
    pub planned_z: [f64; 2],
    pub built_z: [f64; 2],
    /// The built volume's change from the plan's, as a fraction, where
    /// both are known (not a laminate slab's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_change: Option<f64>,
}

impl Fit {
    /// The faces lie on the plan's outline: within [`PARITY_MM`] at every
    /// point, the area between them what sampling the same curves leaves.
    pub fn outline_fits(&self) -> bool {
        self.deviation_mm <= PARITY_MM && self.area_mm2 <= self.allowed_area_mm2
    }

    pub fn holes_fit(&self) -> bool {
        self.built_holes.iter().all(|h| *h == self.planned_holes)
    }

    /// Thickness and position within [`PARITY_MM`].
    pub fn heights_fit(&self) -> bool {
        self.planned_z
            .iter()
            .zip(&self.built_z)
            .all(|(a, b)| (a - b).abs() <= PARITY_MM)
    }

    /// The volume within [`PARITY_VOLUME`], where it is compared.
    pub fn volume_fits(&self) -> bool {
        self.volume_change.is_none_or(|c| c.abs() <= PARITY_VOLUME)
    }

    pub fn fits(&self) -> bool {
        self.outline_fits() && self.holes_fit() && self.heights_fit() && self.volume_fits()
    }
}

/// How a built body and the plan disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    /// The plan holds the body; the build made none that fits it.
    PlannedNotBuilt,
    /// The build made a flat body the plan does not hold.
    BuiltNotPlanned,
}

/// One body where a build differs from its plan.
#[derive(Clone, Debug, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct Difference {
    pub problem: Problem,
    pub kind: BodyKind,
    pub source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<CopperLayer>,
    /// The plan body's name (planned, not built).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The planned body (planned, not built), or the built one.
    pub measure: Measure,
    /// Bodies built of the same object, kind and layer that no planned
    /// body took (planned, not built): what was built instead.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub instead: Vec<Measure>,
    /// How the nearest body built of that object, kind and layer fits the
    /// planned one (planned, not built; `None` when none was built).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fit: Option<Fit>,
}

impl Difference {
    /// The difference as one line of text, starting `planned, not built`
    /// or `built, not planned`.
    pub fn text(&self) -> String {
        let what = match self.problem {
            Problem::PlannedNotBuilt => "planned, not built",
            Problem::BuiltNotPlanned => "built, not planned",
        };
        format!(
            "{what}: {} {:?} {:?} {:?} box {:?}–{:?} volume {:?}; nearest built fit: {:?}; built of that object instead: {:?}",
            self.body.as_deref().unwrap_or("-"),
            self.kind,
            self.source,
            self.layer,
            self.measure.min,
            self.measure.max,
            self.measure.volume,
            self.fit,
            self.instead
                .iter()
                .map(|m| (m.min, m.max, m.volume))
                .collect::<Vec<_>>()
        )
    }
}

/// A build checked against its plan ([`check`]).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Check {
    /// Flat bodies the plan holds.
    pub planned: usize,
    /// Flat bodies the build made (a slab cut into pieces counted once).
    pub built: usize,
    /// Of the bodies that fit, the farthest any outline lay from its
    /// plan, mm, and the largest area between them, mm².
    pub max_deviation_mm: f64,
    pub max_area_mm2: f64,
    /// Where they differ; empty when they agree.
    pub differences: Vec<Difference>,
}

/// [`check`]'s differences, one line of text each. Empty when the build
/// and the plan agree.
pub fn parity(plan: &BoardPlan, model: &super::NativeModel) -> Result<Vec<String>> {
    Ok(check(plan, model, &mut || Ok(()))?
        .differences
        .iter()
        .map(Difference::text)
        .collect())
}

/// A built flat body: as compared, and its top and bottom faces' outlines
/// (prepared when first compared).
struct Built {
    compared: Compared,
    top: fit::Rings,
    bottom: fit::Rings,
    prepared: Option<(fit::Prepared, fit::Prepared)>,
}

impl Built {
    fn faces(&mut self) -> &(fit::Prepared, fit::Prepared) {
        let (top, bottom) = (&self.top, &self.bottom);
        self.prepared
            .get_or_insert_with(|| (top.prepare(), bottom.prepare()))
    }
}

/// How `built` fits `planned`, whose outline is `outline`.
fn fit_of(planned: &Compared, z: [f64; 2], outline: &fit::Prepared, built: &mut Built) -> Fit {
    let volume_change = match (planned.volume, built.compared.volume) {
        (Some(a), Some(b)) if a.abs() > 0.0 => Some((b - a) / a),
        _ => None,
    };
    let built_z = [built.compared.min[2], built.compared.max[2]];
    let (top, bottom) = built.faces();
    let (up, down) = (outline.apart(top), outline.apart(bottom));
    Fit {
        area_mm2: up.area.max(down.area),
        allowed_area_mm2: up.allowed_area.min(down.allowed_area),
        deviation_mm: up.deviation.max(down.deviation),
        planned_holes: outline.holes,
        built_holes: [top.holes, bottom.holes],
        planned_z: z,
        built_z,
        volume_change,
    }
}

/// Where `model`'s flat bodies differ from `plan`'s, by geometry fit:
/// each plan body must be built once, of its kind, object and layer, its
/// top and bottom faces on the plan's loops (every point within
/// [`PARITY_MM`], the area between them no more than sampling the same
/// curves leaves: [`fit`]), with the plan's holes, between the plan's
/// heights (within [`PARITY_MM`]) and its volume, where both say one,
/// within [`PARITY_VOLUME`]; and no flat body may be built that the plan
/// lacks. Laminate slabs are compared by outline, not volume. A slab the
/// kernel cut into pieces (laminate left standing in a fill's clearance)
/// counts as the one body it was planned as, its pieces' faces together.
/// The build files a via's bodies under no layer (a via shows with every
/// layer), so a via ring's layer is not compared.
///
/// `step` runs before each built body is measured (its faces read here,
/// and its volume on first use), so a caller can count and stop a long
/// check; its error ends the check.
pub fn check(
    plan: &BoardPlan,
    model: &super::NativeModel,
    step: &mut dyn FnMut() -> Result<()>,
) -> Result<Check> {
    let natives = model.native_geometry()?;
    let object = |item: Option<u64>| -> Object {
        let Some(source) = item.and_then(|pick| model.sources.iter().find(|s| s.pick_id == pick))
        else {
            return Object::Board;
        };
        if let Some(hole) = &source.hole {
            return Object::Hole(hole.id);
        }
        if let (Some(instance), Some(tie)) = (source.instance, &source.tie) {
            return Object::Bridge(instance, tie.group, tie.bridge);
        }
        match (
            source.instance,
            source.pad,
            source.track,
            source.via,
            source.fill,
        ) {
            (Some(instance), Some(pad), ..) => Object::Pad(instance, pad),
            (_, _, Some(track), ..) => Object::Track(track),
            (_, _, _, Some(via), _) => Object::Via(via),
            (_, _, _, _, Some(fill)) => Object::Fill(fill),
            _ => Object::Board,
        }
    };
    let mut built: Vec<Built> = Vec::new();
    for (index, g) in natives.iter().enumerate() {
        if !FLAT.contains(&g.kind) {
            continue;
        }
        step()?;
        let exact = model.native_body(index).ok_or_else(|| {
            Error::Verification(format!("flat body {index} has no evaluated body"))
        })?;
        let top = fit::face_rings(exact, g.max[2])?;
        let bottom = fit::face_rings(exact, g.min[2])?;
        let compared = Compared {
            kind: g.kind,
            object: object(g.item),
            layer: g.layer,
            min: g.min,
            max: g.max,
            // A slab's outline is compared, not its volume (measuring it
            // costs more than building it).
            volume: (g.kind != BodyKind::Substrate).then(|| g.volume.get()),
        };
        // The pieces of one slab share its z span; slabs differ in it.
        let piece_of = built.iter_mut().find(|s| {
            compared.kind == BodyKind::Substrate
                && s.compared.kind == BodyKind::Substrate
                && (s.compared.min[2] - compared.min[2]).abs() <= PARITY_MM
                && (s.compared.max[2] - compared.max[2]).abs() <= PARITY_MM
        });
        match piece_of {
            Some(slab) => {
                for i in 0..3 {
                    slab.compared.min[i] = slab.compared.min[i].min(compared.min[i]);
                    slab.compared.max[i] = slab.compared.max[i].max(compared.max[i]);
                }
                slab.top.extend(top);
                slab.bottom.extend(bottom);
            }
            None => built.push(Built {
                compared,
                top,
                bottom,
                prepared: None,
            }),
        }
    }
    let built_count = built.len();
    let mut groups: std::collections::BTreeMap<_, Vec<Built>> = Default::default();
    for body in built {
        groups.entry(body.compared.key()).or_default().push(body);
    }
    let mut planned_count = 0;
    let mut missing = Vec::new();
    let (mut max_deviation, mut max_area) = (0.0_f64, 0.0_f64);
    for body in plan.bodies() {
        planned_count += 1;
        let (min, max) = body.bounds()?;
        let planned = Compared {
            kind: body.kind,
            object: body.source.object(),
            layer: match body.source {
                Origin::Via { .. } => None,
                _ => body.layer,
            },
            min,
            max,
            volume: body.volume(),
        };
        let group = groups.entry(planned.key()).or_default();
        let mut outline = None;
        let mut taken = None;
        // A fit is worked out only for a body whose box is the plan's: a
        // body that fits has it.
        for (at, candidate) in group.iter_mut().enumerate() {
            if planned.box_off(&candidate.compared) > PARITY_MM {
                continue;
            }
            let outline = match &outline {
                Some(o) => o,
                None => outline.insert(fit::plan_rings(&body.board_loops())?.prepare()),
            };
            let fit = fit_of(&planned, body.z, outline, candidate);
            if fit.fits() {
                taken = Some((at, fit));
                break;
            }
        }
        match taken {
            Some((at, fit)) => {
                max_deviation = max_deviation.max(fit.deviation_mm);
                max_area = max_area.max(fit.area_mm2);
                group.swap_remove(at);
            }
            None => {
                // How the nearest body of the object was built instead.
                let nearest = group.iter_mut().min_by(|a, b| {
                    planned
                        .box_off(&a.compared)
                        .total_cmp(&planned.box_off(&b.compared))
                });
                let fit = match nearest {
                    Some(candidate) => {
                        let outline = match &outline {
                            Some(o) => o,
                            None => outline.insert(fit::plan_rings(&body.board_loops())?.prepare()),
                        };
                        Some(fit_of(&planned, body.z, outline, candidate))
                    }
                    None => None,
                };
                missing.push((body.name.clone(), planned, fit));
            }
        }
    }
    let mut differences = Vec::new();
    for (name, planned, fit) in missing {
        let instead = groups
            .get(&planned.key())
            .into_iter()
            .flatten()
            .map(|b| b.compared.measure())
            .collect();
        differences.push(Difference {
            problem: Problem::PlannedNotBuilt,
            kind: planned.kind,
            source: planned.object.into(),
            layer: planned.layer,
            body: Some(name),
            measure: planned.measure(),
            instead,
            fit,
        });
    }
    for body in groups.into_values().flatten() {
        differences.push(Difference {
            problem: Problem::BuiltNotPlanned,
            kind: body.compared.kind,
            source: body.compared.object.into(),
            layer: body.compared.layer,
            body: None,
            measure: body.compared.measure(),
            instead: Vec::new(),
            fit: None,
        });
    }
    Ok(Check {
        planned: planned_count,
        built: built_count,
        max_deviation_mm: max_deviation,
        max_area_mm2: max_area,
        differences,
    })
}

// ---------------------------------------------------------------------------
// Zero-rebuild instanced 3D panel preview
// ---------------------------------------------------------------------------

/// One instanced unit-board slot inside a [`PanelPlan`].
///
/// Holds only the rigid transform from single-board coordinates into panel
/// coordinates; every copper and laminate body of the unit [`BoardPlan`] (and
/// its already-tessellated `Arc<Mesh>`) is reused without rebuilding.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelBoardInstance {
    pub index: usize,
    pub col: Option<u32>,
    pub row: Option<u32>,
    pub label: String,
    /// Board-to-panel 2D transform (`origin` and `angle_deg`, never flipped).
    pub frame: Frame,
    /// Occupied unit bounding box `[min, max]` in panel mm.
    pub box_mm: ([f64; 2], [f64; 2]),
    /// Whole-degree counter-clockwise rotation (`0`, `90`, `180`, or `270`).
    pub rotation_deg: u16,
}

impl PanelBoardInstance {
    /// Rigid 3D placement matrix mapping unit-board geometry into this panel slot.
    pub fn place(&self) -> crate::scene::Place {
        self.frame.place_3d()
    }
}

/// One V-score cut line across the panel for 3D preview rendering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelVScore {
    pub from: Point,
    pub to: Point,
    pub axis: sparksmith_core::fabrication::panel::VScoreAxis,
    pub z_top: f64,
    pub z_bottom: f64,
    pub groove_depth_mm: f64,
}

/// One non-plated mechanical hole on the panel (tooling or mouse-bite drill).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelHole {
    pub at: Point,
    pub diameter_mm: f64,
    pub z: [f64; 2],
}

/// One global SMT fiducial marker on the panel rails.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelFiducialMark {
    pub at: Point,
    pub pad_dia_mm: f64,
    pub mask_dia_mm: f64,
    pub layer: CopperLayer,
}

/// Zero-rebuild instanced 3D panel preview built from a project's
/// [`PanelSpec`](sparksmith_core::model::panel::PanelSpec) and its single-board
/// [`BoardPlan`].
///
/// The unit board's copper and laminate meshes are never duplicated or rebuilt:
/// each entry in [`Self::slots`] carries only its rigid transform, while
/// panel-only features (perimeter rails, breakaway mouse-bite tabs, V-score
/// lines, tooling holes and rail fiducials) are described once in panel space.
#[derive(Clone, Debug)]
pub struct PanelPlan {
    /// Number of flat bodies in the referenced single-board [`BoardPlan`].
    pub unit_body_count: usize,
    pub unit_bounds: ([f64; 2], [f64; 2]),
    pub panel_bounds: ([f64; 2], [f64; 2]),
    pub board_thickness_mm: f64,
    pub slots: Vec<PanelBoardInstance>,
    /// Disjoint perimeter conveyor rail substrate slabs (with rail tooling holes
    /// punched out).
    pub rails: Vec<PlanBody>,
    /// Breakaway mouse-bite bridge tabs (with perforation drill holes punched out).
    pub tabs: Vec<PlanBody>,
    pub vscores: Vec<PanelVScore>,
    pub tooling_holes: Vec<PanelHole>,
    pub mouse_bite_holes: Vec<PanelHole>,
    /// Global rail fiducial copper discs.
    pub fiducials: Vec<PlanBody>,
    pub fiducial_marks: Vec<PanelFiducialMark>,
}

impl PanelPlan {
    /// Every panel-only flat body (perimeter rails, breakaway tabs, and rail
    /// fiducial copper discs) in deterministic order.
    pub fn extra_bodies(&self) -> impl Iterator<Item = &PlanBody> {
        self.rails.iter().chain(&self.tabs).chain(&self.fiducials)
    }

    /// Instance already-built single-board 3D [`Geometry`](crate::scene::Geometry)
    /// across every panel slot with zero mesh or copper rebuild: every returned
    /// entry shares the exact same `Arc<Mesh>` as its unit-board source and
    /// composes only its [`Place`](crate::scene::Place) and transformed bounds.
    pub fn instance_geometry(
        &self,
        unit_geometry: &[crate::scene::Geometry],
    ) -> Vec<crate::scene::Geometry> {
        let mut out = Vec::with_capacity(self.slots.len().saturating_mul(unit_geometry.len()));
        for slot in &self.slots {
            let slot_place = slot.place();
            for geom in unit_geometry {
                let composed = match &geom.place {
                    Some(existing) => slot_place.then(existing),
                    None => slot_place,
                };
                let (min, max) = transformed_aabb(&slot_place, geom.min, geom.max);
                let mut cloned = geom.clone();
                cloned.place = Some(composed);
                cloned.min = min;
                cloned.max = max;
                out.push(cloned);
            }
        }
        out
    }
}

/// Build a zero-rebuild instanced [`PanelPlan`] when `project.production.panel`
/// is set; returns `Ok(None)` when no panel specification is configured.
pub fn panel_plan(project: &Project, base_plan: &BoardPlan) -> Result<Option<PanelPlan>> {
    let Some(spec) = project.production.panel.as_ref() else {
        return Ok(None);
    };
    panel_plan_for(project, spec, base_plan).map(Some)
}

/// Build a zero-rebuild instanced [`PanelPlan`] for an explicit `spec` reusing
/// the already-computed single-board `base_plan` without duplicating or
/// regenerating any unit-board copper.
pub fn panel_plan_for(
    project: &Project,
    spec: &sparksmith_core::model::panel::PanelSpec,
    base_plan: &BoardPlan,
) -> Result<PanelPlan> {
    let resolved = sparksmith_core::fabrication::panel::ResolvedPanel::resolve(project, spec)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let thickness = board_thickness(project);
    let z_slab = (0.0, thickness);

    let slots: Vec<PanelBoardInstance> = resolved
        .slots
        .iter()
        .map(|s| PanelBoardInstance {
            index: s.index,
            col: s.col,
            row: s.row,
            label: s.label.clone(),
            frame: Frame {
                origin: s.transform.translate,
                angle_deg: s.transform.rotation_deg,
                flipped: false,
            },
            box_mm: (s.box_mm.min, s.box_mm.max),
            rotation_deg: s.rotation_deg,
        })
        .collect();

    let tooling_holes: Vec<PanelHole> = resolved
        .tooling_holes
        .iter()
        .filter_map(|h| match h.feature {
            sparksmith_core::fabrication::drill::HoleFeature::Round { at, diameter }
                if diameter > 0.0 =>
            {
                Some(PanelHole {
                    at,
                    diameter_mm: diameter,
                    z: [0.0, thickness],
                })
            }
            _ => None,
        })
        .collect();

    let mouse_bite_holes: Vec<PanelHole> = resolved
        .mouse_bite_holes
        .iter()
        .filter_map(|h| match h.feature {
            sparksmith_core::fabrication::drill::HoleFeature::Round { at, diameter }
                if diameter > 0.0 =>
            {
                Some(PanelHole {
                    at,
                    diameter_mm: diameter,
                    z: [0.0, thickness],
                })
            }
            _ => None,
        })
        .collect();

    // Perimeter conveyor rails: 4 disjoint rectangles (full-width top/bottom,
    // interior-height left/right) with any contained tooling holes punched out.
    let [rail_t, rail_b, rail_l, rail_r] = resolved.rails_mm;
    let pmin = resolved.panel_bounds.min;
    let pmax = resolved.panel_bounds.max;
    let rail_rects: [(&str, [f64; 2], [f64; 2]); 4] = [
        (
            "panel_rail_bottom",
            [pmin[0], pmin[1]],
            [pmax[0], pmin[1] + rail_b],
        ),
        (
            "panel_rail_top",
            [pmin[0], pmax[1] - rail_t],
            [pmax[0], pmax[1]],
        ),
        (
            "panel_rail_left",
            [pmin[0], pmin[1] + rail_b],
            [pmin[0] + rail_l, pmax[1] - rail_t],
        ),
        (
            "panel_rail_right",
            [pmax[0] - rail_r, pmin[1] + rail_b],
            [pmax[0], pmax[1] - rail_t],
        ),
    ];

    let mut rails = Vec::new();
    for (name, lo, hi) in rail_rects {
        if hi[0] - lo[0] <= 1e-4 || hi[1] - lo[1] <= 1e-4 {
            continue;
        }
        let Some(outer) = rect_contour(lo, hi) else {
            continue;
        };
        let mut loops = vec![outer];
        for hole in &tooling_holes {
            let r = hole.diameter_mm * 0.5;
            if hole.at[0] - r > lo[0] + 1e-4
                && hole.at[0] + r < hi[0] - 1e-4
                && hole.at[1] - r > lo[1] + 1e-4
                && hole.at[1] + r < hi[1] - 1e-4
            {
                loops.push(Contour::Circle {
                    center: hole.at,
                    radius: r,
                });
            }
        }
        rails.push(PlanBody::new(
            name.to_owned(),
            BodyKind::Substrate,
            Origin::Laminate(Level::Dielectric(0)),
            None,
            None,
            z_slab,
            Frame::BOARD,
            loops,
        )?);
    }

    // Breakaway mouse-bite bridge tabs grouped by each perforation cluster.
    let mut tabs = Vec::new();
    if let Some(mb) = spec.mouse_bite_spec() {
        let cluster = usize::try_from(mb.hole_count).unwrap_or(0);
        if cluster >= 2 {
            let tab_w = mb.tab_width_nm.to_mm_f64();
            let bridge_span = resolved
                .inter_board_gap_mm
                .unwrap_or(2.0)
                .max(mb.hole_dia_nm.to_mm_f64() * 2.0);
            for (idx, chunk) in mouse_bite_holes.chunks(cluster).enumerate() {
                if chunk.is_empty() {
                    continue;
                }
                let mut x0 = f64::INFINITY;
                let mut x1 = f64::NEG_INFINITY;
                let mut y0 = f64::INFINITY;
                let mut y1 = f64::NEG_INFINITY;
                for h in chunk {
                    x0 = x0.min(h.at[0]);
                    x1 = x1.max(h.at[0]);
                    y0 = y0.min(h.at[1]);
                    y1 = y1.max(h.at[1]);
                }
                let horizontal = (x1 - x0) >= (y1 - y0);
                let cx = 0.5 * (x0 + x1);
                let cy = 0.5 * (y0 + y1);
                let (lo, hi) = if horizontal {
                    (
                        [cx - tab_w * 0.5, cy - bridge_span * 0.5],
                        [cx + tab_w * 0.5, cy + bridge_span * 0.5],
                    )
                } else {
                    (
                        [cx - bridge_span * 0.5, cy - tab_w * 0.5],
                        [cx + bridge_span * 0.5, cy + tab_w * 0.5],
                    )
                };
                let Some(outer) = rect_contour(lo, hi) else {
                    continue;
                };
                let mut loops = Vec::with_capacity(1 + chunk.len());
                loops.push(outer);
                for h in chunk {
                    let r = h.diameter_mm * 0.5;
                    if h.at[0] - r > lo[0] + 1e-4
                        && h.at[0] + r < hi[0] - 1e-4
                        && h.at[1] - r > lo[1] + 1e-4
                        && h.at[1] + r < hi[1] - 1e-4
                    {
                        loops.push(Contour::Circle {
                            center: h.at,
                            radius: r,
                        });
                    }
                }
                tabs.push(PlanBody::new(
                    format!("panel_tab_{idx}"),
                    BodyKind::Substrate,
                    Origin::Laminate(Level::Dielectric(0)),
                    None,
                    None,
                    z_slab,
                    Frame::BOARD,
                    loops,
                )?);
            }
        }
    }

    let groove_depth = (thickness / 3.0).max(0.0);
    let vscores: Vec<PanelVScore> = resolved
        .vscores
        .iter()
        .map(|v| PanelVScore {
            from: v.from,
            to: v.to,
            axis: v.axis,
            z_top: thickness,
            z_bottom: 0.0,
            groove_depth_mm: groove_depth,
        })
        .collect();

    let mut fiducials = Vec::with_capacity(resolved.fiducials.len());
    let mut fiducial_marks = Vec::with_capacity(resolved.fiducials.len());
    for (idx, fid) in resolved.fiducials.iter().enumerate() {
        let layer = CopperLayer::from(fid.side);
        let z = span(project, layer)?;
        fiducials.push(PlanBody::new(
            format!("panel_fiducial_{idx}_{}", super::layer_slug(layer)),
            BodyKind::PadCopper,
            Origin::Laminate(Level::Dielectric(0)),
            None,
            Some(layer),
            z,
            Frame::BOARD,
            vec![Contour::Circle {
                center: fid.at,
                radius: fid.pad_dia_mm * 0.5,
            }],
        )?);
        fiducial_marks.push(PanelFiducialMark {
            at: fid.at,
            pad_dia_mm: fid.pad_dia_mm,
            mask_dia_mm: fid.mask_dia_mm,
            layer,
        });
    }

    Ok(PanelPlan {
        unit_body_count: base_plan.bodies().count(),
        unit_bounds: (resolved.unit_bounds.min, resolved.unit_bounds.max),
        panel_bounds: (resolved.panel_bounds.min, resolved.panel_bounds.max),
        board_thickness_mm: thickness,
        slots,
        rails,
        tabs,
        vscores,
        tooling_holes,
        mouse_bite_holes,
        fiducials,
        fiducial_marks,
    })
}

fn rect_contour(lo: Point, hi: Point) -> Option<Contour> {
    polygon(&[lo, [hi[0], lo[1]], hi, [lo[0], hi[1]]])
}

fn transformed_aabb(
    place: &crate::scene::Place,
    min: [f64; 3],
    max: [f64; 3],
) -> ([f64; 3], [f64; 3]) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let p = place.point(crate::geom::Vec3::new(
                    if ix == 0 { min[0] } else { max[0] },
                    if iy == 0 { min[1] } else { max[1] },
                    if iz == 0 { min[2] } else { max[2] },
                ));
                let coords = [p.x, p.y, p.z];
                for axis in 0..3 {
                    lo[axis] = lo[axis].min(coords[axis]);
                    hi[axis] = hi[axis].max(coords[axis]);
                }
            }
        }
    }
    (lo, hi)
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use sparksmith_core::library::Outline;
    use sparksmith_core::model::fill::{
        Fill, FillRegion, FillSettings, FilledCopper, FilledRegion,
    };

    #[test]
    fn fill_key_distinguishes_hole_boundaries_across_regions() {
        let pt = crate::test_units::pt;
        let loop_a = vec![
            pt([0.0, 0.0]),
            pt([10.0, 0.0]),
            pt([10.0, 10.0]),
            pt([0.0, 10.0]),
        ];
        let loop_b = vec![
            pt([2.0, 2.0]),
            pt([4.0, 2.0]),
            pt([4.0, 4.0]),
            pt([2.0, 4.0]),
        ];
        let loop_c = vec![
            pt([20.0, 0.0]),
            pt([30.0, 0.0]),
            pt([30.0, 10.0]),
            pt([20.0, 10.0]),
        ];
        let mut first = Fill {
            id: 1,
            name: "GND".into(),
            net: None,
            layer: CopperLayer::Top,
            region: FillRegion::Drawn,
            outline: Outline {
                start: pt([0.0, 0.0]),
                segments: Vec::new(),
            },
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: Some(FilledCopper {
                key: String::new(),
                regions: vec![
                    FilledRegion {
                        outer: loop_a.clone(),
                        holes: vec![loop_b.clone()],
                    },
                    FilledRegion {
                        outer: loop_c.clone(),
                        holes: Vec::new(),
                    },
                ],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            }),
        };
        let mut second = first.clone();
        second.computed = Some(FilledCopper {
            key: String::new(),
            regions: vec![
                FilledRegion {
                    outer: loop_a,
                    holes: Vec::new(),
                },
                FilledRegion {
                    outer: loop_b,
                    holes: vec![loop_c],
                },
            ],
            removed_islands: 0,
            removed_spokes: Vec::new(),
        });
        assert_ne!(
            fill_key(&first, (0.0, 0.035)),
            fill_key(&second, (0.0, 0.035))
        );
        first.computed = second.computed.clone();
        assert_eq!(
            fill_key(&first, (0.0, 0.035)),
            fill_key(&second, (0.0, 0.035))
        );
    }
}

#[cfg(test)]
mod panel_plan_tests {
    use super::*;
    use sparksmith_core::model::panel::{
        DepanelMethod, MouseBiteSpec, PanelFiducial, PanelLayout, PanelSlot, PanelSpec,
        PanelToolingHole, PerimeterRails,
    };
    use sparksmith_core::units::{Nm, PointNm};
    use std::sync::Arc;

    fn nm(mm: f64) -> Nm {
        Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
    }

    fn pt(x_mm: f64, y_mm: f64) -> PointNm {
        PointNm::new(nm(x_mm), nm(y_mm))
    }

    #[test]
    fn panel_plan_2x3_alternating_180_instances_all_slots_and_rails_with_zero_copper_rebuild()
    -> Result<()> {
        let _context = crate::looks::test_context()?.enter();
        let mut project = sparksmith_core::Engine::demo()
            .map_err(|e| Error::Invalid(e.to_string()))?
            .project()
            .clone();
        let unit_bounds = project.board().bounds();
        let unit_w = unit_bounds.size()[0];
        let unit_h = unit_bounds.size()[1];

        let rail = 5.0;
        let gap = 2.0;
        let pitch_x = unit_w + gap;
        let pitch_y = unit_h + gap;
        let panel_w = rail + pitch_x + unit_w + rail;
        let panel_h = rail + 2.0 * pitch_y + unit_h + rail;

        project.production.panel = Some(PanelSpec {
            layout: PanelLayout::Grid {
                cols: 2,
                rows: 3,
                pitch_x_nm: nm(pitch_x),
                pitch_y_nm: nm(pitch_y),
                alternate_rows_180: true,
                alternate_cols_180: false,
            },
            depanel: DepanelMethod::Hybrid,
            rails: PerimeterRails::uniform(nm(rail)),
            tooling_holes: vec![
                PanelToolingHole {
                    at: pt(2.5, 2.5),
                    diameter_nm: nm(2.0),
                },
                PanelToolingHole {
                    at: pt(panel_w - 2.5, 2.5),
                    diameter_nm: nm(2.0),
                },
                PanelToolingHole {
                    at: pt(2.5, panel_h - 2.5),
                    diameter_nm: nm(2.0),
                },
                PanelToolingHole {
                    at: pt(panel_w - 2.5, panel_h - 2.5),
                    diameter_nm: nm(2.0),
                },
            ],
            fiducials: vec![
                PanelFiducial {
                    at: pt(8.0, 2.5),
                    pad_diameter_nm: nm(1.0),
                    mask_diameter_nm: nm(2.0),
                    side: Layer::Top,
                },
                PanelFiducial {
                    at: pt(panel_w - 8.0, panel_h - 2.5),
                    pad_diameter_nm: nm(1.0),
                    mask_diameter_nm: nm(2.0),
                    side: Layer::Bottom,
                },
            ],
            hybrid_mouse_bite: Some(MouseBiteSpec::default()),
            hybrid_vscore_horizontal: Some(false),
            hybrid_vscore_vertical: Some(true),
            boards: Vec::new(),
            rationale: None,
        });

        let base_plan = of(&project)?;
        let panel = panel_plan(&project, &base_plan)?
            .ok_or_else(|| Error::Verification("expected panel plan".into()))?;

        // 2 × 3 = 6 instanced board slots with alternating 180° odd rows.
        assert_eq!(panel.slots.len(), 6);
        assert_eq!(panel.unit_body_count, base_plan.bodies().count());
        for slot in &panel.slots {
            let row = slot
                .row
                .ok_or_else(|| Error::Verification("grid row".into()))?;
            let expected_rot = if row % 2 == 1 { 180 } else { 0 };
            assert_eq!(slot.rotation_deg, expected_rot, "slot {}", slot.label);
            assert!((slot.frame.angle_deg - f64::from(expected_rot)).abs() < 1e-9);

            // Verify unit corners map into slot.box_mm accurately.
            let c0 = slot.frame.apply(unit_bounds.min);
            let c1 = slot.frame.apply(unit_bounds.max);
            let min_x = c0[0].min(c1[0]);
            let max_x = c0[0].max(c1[0]);
            let min_y = c0[1].min(c1[1]);
            let max_y = c0[1].max(c1[1]);
            assert!((min_x - slot.box_mm.0[0]).abs() < 1e-6);
            assert!((max_x - slot.box_mm.1[0]).abs() < 1e-6);
            assert!((min_y - slot.box_mm.0[1]).abs() < 1e-6);
            assert!((max_y - slot.box_mm.1[1]).abs() < 1e-6);
        }

        // 4 perimeter rails with corner tooling holes punched into top/bottom rails.
        assert_eq!(panel.rails.len(), 4);
        assert_eq!(panel.tooling_holes.len(), 4);
        let punched_holes: usize = panel
            .rails
            .iter()
            .map(|r| r.loops.len().saturating_sub(1))
            .sum();
        assert_eq!(punched_holes, 4);

        // V-score lines on vertical seams, mouse-bite tabs on horizontal seams, 2 fiducials.
        assert!(!panel.vscores.is_empty());
        assert!(!panel.tabs.is_empty());
        assert!(!panel.mouse_bite_holes.is_empty());
        assert_eq!(panel.fiducials.len(), 2);
        assert_eq!(panel.fiducial_marks.len(), 2);

        // Zero copper rebuild proof: mesh the single unit board once, then
        // instance across all 6 panel slots and verify every copper/substrate
        // mesh shares the exact same Arc<Mesh> handle.
        let sources = crate::project::mesh::plan_sources(&base_plan);
        let (meshed, stats) = crate::project::mesh::bodies(
            &base_plan,
            &sources,
            &mut crate::project::mesh::Memo::default(),
        )?;
        assert!(stats.meshed > 0);
        let unit_geom: Vec<crate::scene::Geometry> =
            meshed.into_iter().map(|m| m.geometry).collect();
        let instanced = panel.instance_geometry(&unit_geom);
        assert_eq!(instanced.len(), 6 * unit_geom.len());
        for (slot_idx, slot) in panel.slots.iter().enumerate() {
            let chunk = &instanced[slot_idx * unit_geom.len()..(slot_idx + 1) * unit_geom.len()];
            for (orig, inst) in unit_geom.iter().zip(chunk) {
                assert!(
                    Arc::ptr_eq(&inst.mesh, &orig.mesh),
                    "slot {} must share unit mesh without rebuilding",
                    slot.label
                );
            }
        }
        Ok(())
    }

    #[test]
    fn panel_plan_supports_mixed_rotations_and_returns_none_without_panel() -> Result<()> {
        let _context = crate::looks::test_context()?.enter();
        let mut project = sparksmith_core::Engine::demo()
            .map_err(|e| Error::Invalid(e.to_string()))?
            .project()
            .clone();
        let base_plan = of(&project)?;
        assert!(panel_plan(&project, &base_plan)?.is_none());

        let unit_bounds = project.board().bounds();
        let step = unit_bounds.size()[0].max(unit_bounds.size()[1]) + 4.0;
        project.production.panel = Some(PanelSpec {
            layout: PanelLayout::Mixed {
                slots: vec![
                    PanelSlot {
                        board_id: None,
                        origin: pt(0.0, 0.0),
                        rotation_mdeg: sparksmith_core::units::Angle::ZERO,
                        array: None,
                        label: Some("A".into()),
                    },
                    PanelSlot {
                        board_id: None,
                        origin: pt(step, 0.0),
                        rotation_mdeg: sparksmith_core::units::Angle::from_deg_i32(90)
                            .expect("90 deg"),
                        array: None,
                        label: Some("B".into()),
                    },
                    PanelSlot {
                        board_id: None,
                        origin: pt(0.0, step),
                        rotation_mdeg: sparksmith_core::units::Angle::from_deg_i32(180)
                            .expect("180 deg"),
                        array: None,
                        label: Some("C".into()),
                    },
                    PanelSlot {
                        board_id: None,
                        origin: pt(step, step),
                        rotation_mdeg: sparksmith_core::units::Angle::from_deg_i32(270)
                            .expect("270 deg"),
                        array: None,
                        label: Some("D".into()),
                    },
                ],
            },
            depanel: DepanelMethod::VScore,
            rails: PerimeterRails::default(),
            tooling_holes: Vec::new(),
            fiducials: Vec::new(),
            hybrid_mouse_bite: None,
            hybrid_vscore_horizontal: None,
            hybrid_vscore_vertical: None,
            boards: Vec::new(),
            rationale: None,
        });
        let panel = panel_plan(&project, &base_plan)?
            .ok_or_else(|| Error::Verification("expected mixed panel plan".into()))?;
        assert_eq!(panel.slots.len(), 4);
        assert_eq!(
            panel
                .slots
                .iter()
                .map(|s| s.rotation_deg)
                .collect::<Vec<_>>(),
            vec![0, 90, 180, 270]
        );
        assert!(panel.rails.is_empty());
        Ok(())
    }
}
