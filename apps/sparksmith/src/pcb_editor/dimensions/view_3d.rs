//! PCB 3D's adapter: picking on the model, and the frame that runs the
//! shared tool, drawing and in-place editing over the 3D view.
//!
//! What a click picks is what the pointer highlights, as Solidcraft
//! pre-highlights ([`crate::viewport::surface`]): an edge of a part or of
//! the board within Solidcraft's 6 points of the pointer, in front,
//! nearest first; else the face under it (the board's top or side near
//! its outline is that board edge). A model pick is named by the host
//! (`layout::dimensions::model::pick`) and traced once, so a sloped face or
//! one parallel to the board is refused in the tool card, in the trace's
//! words, before anything is committed. Hover reads the cached meshes
//! only; nothing here rebuilds geometry or traces a model but a pick.
use super::draw::Surface;
use super::state::{PendingFollowedFace, Picked, seat, words};
use crate::pcb_editor::floorplan_paint::{FloorplanPaintCtx, paint_floorplan_layer};
use crate::pcb_editor::plan_card::FloorplanSelection;
use crate::pcb_editor::{PcbEditor, Tool};
use crate::refusal;
use crate::scene::{MechanicalFacePick, MechanicalOwner, SceneController};
use crate::viewport::Viewport;
use crate::viewport::surface::{Hovered, SurfaceHit, resolve_xray_surface_hit};
use egui::{Pos2, Ui};
use sparksmith_core::interface::assembly_link::NewReference;
use sparksmith_core::layout::dimensions::view;
use sparksmith_core::layout::dimensions::{FeatureGeometry, features, model};
#[cfg(test)]
use sparksmith_core::layout::outline::BoardShapeEvaluator;
use sparksmith_core::library::footprint_source::{SketchCurveId, SketchRef};
use sparksmith_core::model::assembly_link::{AssemblyLinkId, Consumer};
use sparksmith_core::model::board::{BoardShape, ConstraintTarget};
use sparksmith_core::model::dimension::{
    BoardRef, BodyName, FaceName, FeatureRef, FollowedFaceId, PadPoint,
};
use sparksmith_core::{Engine, Id, Layer, Operation, PadId, Project};
use std::path::PathBuf;

/// How near the pointer an edge is taken instead of the face under it
/// (screen points): Solidcraft's edge pick reach (`viewport.rs`, `pick`).
pub(super) const EDGE_REACH_PT: f32 = 6.0;
/// How far from the highlighted edge's point the host may find it
/// (screen points): the display mesh and the model's design may chord a
/// curved edge differently.
const EDGE_SNAP_PT: f64 = 2.0;
/// How near a board edge a pick on the laminate's side must land (screen
/// points), and at least (mm).
const BOARD_REACH_PT: f64 = 8.0;
const BOARD_REACH_MM: f64 = 0.05;

impl Surface for Viewport {
    fn to_screen(&self, p: [f64; 3]) -> Option<Pos2> {
        Viewport::to_screen(self, p)
    }
}

/// What a click would pick under the pointer.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    /// A face or edge of a part's 3D model at a board point; `reach` (mm)
    /// takes the edge.
    Model {
        instance: Id,
        at: [f64; 3],
        reach: f64,
    },
    Pad {
        instance: Id,
        pad: PadId,
    },
    Board {
        curve: SketchCurveId,
        geometry: FeatureGeometry,
    },
    /// A B-Rep face on a rendered linked SolidCraft `.sc` enclosure shell.
    EnclosureFace {
        link: AssemblyLinkId,
        label: String,
        sc_path: PathBuf,
        design_path: PathBuf,
        body: String,
        face: String,
        pick_sc_mm: [f64; 3],
        geometry: usize,
        name: String,
    },
}

/// Whether a mechanical face pick is likely traceable in the board plane
/// (vertical wall square to the board or vertical cylinder/cone axis).
fn is_traceable_enclosure_face(pick: &MechanicalFacePick) -> bool {
    use sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface as S;
    if pick.face_name.is_none() {
        return false;
    }
    match pick.surface {
        Some(S::Plane { .. }) => pick.normal_scene[2].abs() <= 1e-3,
        Some(S::Cylinder { .. } | S::Cone { .. }) => true,
        None => true,
        Some(S::Sphere { .. } | S::Torus { .. }) => false,
    }
}

/// Friendly display name for a newly traced linked `.sc` enclosure face.
fn enclosure_face_display_name(body: &str, face: &str, geometry: &FeatureGeometry) -> String {
    match geometry {
        FeatureGeometry::Line { a, b } => {
            let pa = a.to_mm_f64();
            let pb = b.to_mm_f64();
            let dx = pb[0] - pa[0];
            let dy = pb[1] - pa[1];
            let role = if dx.abs() < 1e-3 {
                "vertical wall"
            } else if dy.abs() < 1e-3 {
                "horizontal wall"
            } else {
                "wall"
            };
            if body.is_empty() {
                format!("{role} ({face})")
            } else {
                format!("{body} · {role}")
            }
        }
        FeatureGeometry::Point { .. } => {
            if body.is_empty() {
                format!("axis ({face})")
            } else {
                format!("{body} · axis")
            }
        }
        _ => {
            if body.is_empty() {
                face.to_owned()
            } else {
                format!("{body} · {face}")
            }
        }
    }
}

impl PcbEditor {
    /// Use `evaluator` as the board sketch engine (a counting one).
    #[cfg(test)]
    pub fn set_board_evaluator(&mut self, evaluator: &'static dyn BoardShapeEvaluator) {
        self.shape.evaluator = Some(evaluator);
    }

    /// What a click would pick under `pos`, and its highlight: hover and
    /// click both ask here, so the highlight is the pick. An edge of a
    /// part body or of the board within [`EDGE_REACH_PT`], in front,
    /// nearest first; else the face under the pointer.
    fn target_at(
        &self,
        project: &Project,
        scene: &SceneController,
        pos: Pos2,
        alt_held: bool,
    ) -> Option<(Target, Hovered)> {
        let viewport = &scene.viewport;
        // The part a body is the 3D model of; pads, copper and fills are
        // not model bodies.
        let part_of = |item: u64| scene.source(item)?.package_instance();
        let board_reach = |at: [f64; 3]| {
            let mm = viewport.mm_per_point(at).unwrap_or(0.0);
            (BOARD_REACH_PT * mm).max(BOARD_REACH_MM)
        };
        let board_at = |at: [f64; 3]| {
            view::board_curve_at(
                project,
                self.shape.evaluator,
                [at[0], at[1]],
                board_reach(at),
            )
        };
        // Unified X-Ray picking priority: in Solid mode nearest hit wins; in
        // X-Ray mode opaque PCB bodies win over front translucent enclosure
        // shells unless no opaque body lies behind, Alt is held, or Pick #1 is
        // already a part and the pointer hovers a traceable enclosure wall.
        let hits = viewport.surface_hits(pos);
        let pick1_is_part = self
            .dims
            .picks
            .first()
            .is_some_and(|p| matches!(p.reference, BoardRef::Part(_)));
        let under = resolve_xray_surface_hit(&hits, alt_held, |h| {
            pick1_is_part
                && scene.mechanical_face_at(h).is_some_and(|m| {
                    matches!(m.owner, MechanicalOwner::PcbAssemblyLink { .. })
                        && is_traceable_enclosure_face(&m)
                })
        });
        let under_enclosure = under.and_then(|hit| {
            let mech = scene.mechanical_face_at(&hit)?;
            let MechanicalOwner::PcbAssemblyLink {
                link_id,
                label,
                sc_path,
                design_path,
            } = mech.owner
            else {
                return None;
            };
            let face = mech.face_name?;
            let existing_name = project
                .assembly_links
                .iter()
                .find(|l| l.id == link_id)
                .and_then(|l| {
                    l.references
                        .iter()
                        .find(|r| r.body.0 == mech.body_name && r.face.0 == face)
                        .map(|r| r.name.clone())
                });
            let name = existing_name.unwrap_or_else(|| format!("{} · {}", mech.body_name, face));
            Some((
                Target::EnclosureFace {
                    link: link_id,
                    label,
                    sc_path,
                    design_path,
                    body: mech.body_name,
                    face,
                    pick_sc_mm: mech.pick_sc_mm,
                    geometry: mech.geometry,
                    name,
                },
                Hovered::Face {
                    geometry: mech.geometry,
                    face: mech.face_index,
                },
            ))
        });
        if let Some((target, hovered)) = under_enclosure {
            return Some((target, hovered));
        }
        // What the pointer is over. On a part's body, a board edge flush
        // with it (J1's front on the bottom edge) is not taken: the part's
        // face or edges are. A board edge is taken off the parts: over the
        // board's own bodies, or just off the board.
        let over_part = under
            .and_then(|hit| hit.item)
            .is_some_and(|item| part_of(item).is_some());
        let edges = viewport.edges_near(pos, EDGE_REACH_PT, |g| match g.item {
            Some(item) => part_of(item).is_some(),
            None => !over_part,
        });
        for e in edges {
            let hovered = Hovered::Edge {
                geometry: e.geometry,
                edge: e.edge,
            };
            match e.item {
                Some(item) => {
                    let Some(instance) = part_of(item) else {
                        continue;
                    };
                    let mm = viewport.mm_per_point(e.point).unwrap_or(0.0);
                    let target = Target::Model {
                        instance,
                        at: e.point,
                        reach: EDGE_SNAP_PT * mm + 1e-3,
                    };
                    return Some((target, hovered));
                }
                // A board-level body's edge (laminate, mask or film) is a
                // board edge where it runs along the outline; an opening's
                // edge is not.
                None => {
                    if let Some((curve, geometry)) = board_at(e.point) {
                        return Some((Target::Board { curve, geometry }, hovered));
                    }
                }
            }
        }
        let hit: SurfaceHit = under?;
        let face = Hovered::Face {
            geometry: hit.geometry,
            face: hit.face,
        };
        if let Some(item) = hit.item {
            let source = scene.source(item)?;
            let instance = source.instance?;
            if let Some(pad) = source.pad {
                return Some((Target::Pad { instance, pad }, face));
            }
            part_of(item)?;
            let target = Target::Model {
                instance,
                at: hit.point,
                reach: 0.0,
            };
            return Some((target, face));
        }
        // The laminate's side, or a board-level top or bottom near the
        // outline: the board curve there, shown by the face's edge along it
        // when one is within reach.
        let (curve, geometry) = board_at(hit.point)?;
        let shown = viewport
            .edge_near(&hit, pos, BOARD_REACH_PT as f32)
            .map_or(face, |edge| Hovered::Edge {
                geometry: hit.geometry,
                edge,
            });
        Some((Target::Board { curve, geometry }, shown))
    }

    /// The reference a click on `target` picks, with its geometry in the
    /// board; `Err` says why it cannot be dimensioned.
    fn pick_target(&self, project: &Project, target: &Target) -> Result<Picked, String> {
        match target {
            Target::Model {
                instance,
                at,
                reach,
            } => self.pick_model_at(project, *instance, *at, *reach, None),
            Target::Pad { instance, pad } => self.pick_feature(
                project,
                FeatureRef::Pad {
                    placement: *instance,
                    pad: *pad,
                    at: PadPoint::Centre,
                },
            ),
            Target::Board { curve, geometry } => {
                Ok(self.pick_board(project, SketchRef::Curve(curve.clone()), *geometry))
            }
            Target::EnclosureFace {
                link,
                label,
                sc_path,
                design_path,
                body,
                face,
                pick_sc_mm,
                ..
            } => self.pick_enclosure_face(
                project,
                *link,
                label,
                sc_path,
                design_path,
                body,
                face,
                *pick_sc_mm,
            ),
        }
    }

    /// Resolve a clicked linked `.sc` enclosure B-Rep face: reuses an existing
    /// [`FollowedFaceId`] if `(body, face)` is already followed on `link`, or
    /// traces it via `LinkedDesign::trace` and stages a [`PendingFollowedFace`]
    /// for atomic commit on Enter (leaving zero orphan `FollowedFace` on Esc).
    #[allow(clippy::too_many_arguments)]
    fn pick_enclosure_face(
        &self,
        project: &Project,
        link: AssemblyLinkId,
        label: &str,
        sc_path: &std::path::Path,
        design_path: &std::path::Path,
        body: &str,
        face: &str,
        pick_sc_mm: [f64; 3],
    ) -> Result<Picked, String> {
        let asm_link = project
            .assembly_links
            .iter()
            .find(|l| l.id == link)
            .ok_or_else(|| "The linked design is no longer attached to this board".to_owned())?;

        // 1. Reuse existing FollowedFace if this (body, face) is already followed.
        if let Some(existing) = asm_link
            .references
            .iter()
            .find(|r| r.body.0 == body && r.face.0 == face)
        {
            let reference = BoardRef::FollowedFace {
                link,
                id: existing.id,
            };
            return Ok(Picked {
                words: words(project, self.shape.evaluator, &reference, None, true),
                reference,
                geometry: existing.geometry,
                z: seat(project, Layer::Top),
                pending_followed: None,
            });
        }

        // 2. Following a new enclosure face adds fixed geometry to the board sketch.
        if !matches!(project.board_shape, BoardShape::Sketch(_)) {
            return Err(
                "Convert the board outline to a sketch before dimensioning to an enclosure wall"
                    .into(),
            );
        }

        let copy = sparksmith_io::assembly_link::copy(sc_path).map_err(|e| {
            format!(
                "Could not read the linked design at {}: {e}",
                sc_path.display()
            )
        })?;
        let (linked, newer) =
            sparksmith_solidcraft::linked_design::LinkedDesign::open(&copy.path.to_string_lossy())
                .map_err(|e| format!("Could not open the linked design: {e}"))?;
        if newer {
            return Err(
                "This linked design was saved by a newer SolidCraft than this Sparksmith can read"
                    .into(),
            );
        }
        let board_link = linked
            .board_link(&copy.folder, design_path)
            .map_err(|e| format!("Could not locate this board inside the linked design: {e}"))?;
        let (traced, trace_pick) = linked
            .trace(&board_link, body, face, pick_sc_mm)
            .map_err(|e| refusal::shown_error(&e))?;

        let built_on = sparksmith_io::interface::Publication::open(design_path)
            .ok()
            .and_then(|pub_| pub_.sidecar().ok().flatten())
            .map(|sidecar| {
                linked
                    .built_on(&board_link, &sidecar, face)
                    .into_iter()
                    .filter_map(|u| {
                        let d = sidecar.datums.iter().find(|d| d.token == u.token)?;
                        Some(Consumer {
                            feature: u.feature,
                            datum: d.id,
                            slot: d.slot,
                            via: u.via,
                            token: u.token,
                            name: d.name.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let face_name = enclosure_face_display_name(body, face, &traced.geometry);
        let card_words = if label.is_empty() {
            face_name.clone()
        } else {
            format!("{label} · {face_name}")
        };
        let next_id = FollowedFaceId(asm_link.next_ref);
        let reference = BoardRef::FollowedFace { link, id: next_id };

        Ok(Picked {
            reference,
            geometry: traced.geometry,
            z: seat(project, Layer::Top),
            words: card_words,
            pending_followed: Some(PendingFollowedFace {
                link,
                reference: NewReference {
                    body: BodyName(body.to_owned()),
                    face: FaceName(face.to_owned()),
                    pick: trace_pick,
                    name: face_name,
                    geometry: traced.geometry,
                    built_on,
                },
            }),
        })
    }

    /// A model pick at `at`, a board point on `instance`'s 3D model (on
    /// `body` only, when given), named and traced by the host
    /// (`model::pick_on`): the one way both views make a face or edge
    /// reference.
    pub(super) fn pick_model_at(
        &self,
        project: &Project,
        instance: Id,
        at: [f64; 3],
        reach: f64,
        body: Option<&str>,
    ) -> Result<Picked, String> {
        let evaluator = self
            .shape
            .evaluator
            .ok_or("Dimensions need the sketch evaluator")?;
        let (feature, local) = model::pick_on(project, evaluator, instance, body, at, reach)
            .map_err(|e| refusal::shown_error(&e))?;
        let placement = project
            .placement_of(instance)
            .ok_or("The part is not on the board")?;
        let geometry = view::transformed(local, &view::part_transform(placement));
        let reference = BoardRef::Part(feature);
        Ok(Picked {
            z: seat(project, placement.layer),
            words: words(
                project,
                Some(evaluator),
                &reference,
                Some(&local),
                self.outer_face(project, &reference),
            ),
            reference,
            geometry,
            pending_followed: None,
        })
    }

    /// A footprint feature (a pad, the origin) as a pick.
    pub(super) fn pick_feature(
        &self,
        project: &Project,
        feature: FeatureRef,
    ) -> Result<Picked, String> {
        let local = features::geometry(project, &feature).map_err(|e| refusal::shown_error(&e))?;
        let ConstraintTarget::Placement(id) = feature.target() else {
            return Err("Pick a part's face, edge, hole or pad".into());
        };
        let placement = project
            .placement_of(id)
            .ok_or("The part is not on the board")?;
        let reference = BoardRef::Part(feature);
        Ok(Picked {
            geometry: view::transformed(local, &view::part_transform(placement)),
            z: seat(project, placement.layer),
            words: words(project, self.shape.evaluator, &reference, None, true),
            reference,
            pending_followed: None,
        })
    }

    /// A board curve as a pick.
    pub(super) fn pick_board(
        &self,
        project: &Project,
        board: SketchRef,
        geometry: FeatureGeometry,
    ) -> Picked {
        let reference = BoardRef::Board(board);
        Picked {
            words: words(project, self.shape.evaluator, &reference, None, true),
            reference,
            geometry,
            z: seat(project, Layer::Top),
            pending_followed: None,
        }
    }

    /// PCB 3D's part dimensions, after the view is drawn: the tool's hover,
    /// picks and value, the dimensions drawn, clicks on them and the value
    /// edited in place. `pick` is the view's click this frame. The
    /// operation commits a new dimension, an edited value or a deletion.
    pub fn board_3d(
        &mut self,
        ui: &mut Ui,
        scene: &mut SceneController,
        engine: &Engine,
        pick: Option<Option<u64>>,
    ) -> Option<Operation> {
        self.sync(engine);
        let project = engine.project();
        let rect = scene.viewport.rect()?;
        self.hover_card.card.begin(ui.ctx());
        self.dimension_frame_start(ui, engine);
        // Esc drops a Kelvin anchor pick first, through the 3D view's
        // pick-cancel key.
        if self.anchor_pick.is_some() && crate::keys::pressed(ui.ctx(), "pcb.dimension-cancel") {
            self.anchor_pick = None;
        }
        let armed = self.tool == Tool::Dimension;
        let pointer = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| rect.contains(*p) && ui.rect_contains_pointer(rect));
        let over_label = pointer.is_some_and(|p| self.over_dimension_label(p));
        // The tool's hover: highlighted while nothing but the pointer moves.
        let moving = ui.input(|i| i.pointer.any_down());
        let alt_held = ui.input(|i| i.modifiers.alt);
        let hovered = if armed && !moving && !over_label {
            pointer.and_then(|p| self.target_at(project, scene, p, alt_held).map(|(_, h)| h))
        } else {
            None
        };
        scene.viewport.set_hover(hovered);
        // Without the tool, the part or via under the pointer lights its
        // table row (one ray per pointer move).
        self.hover_3d(scene, pointer.filter(|_| !armed && !moving && !over_label));
        if armed && crate::keys::pressed(ui.ctx(), "pcb.dimension-cancel") {
            self.cancel_dimension();
        }
        let mut operation = None;
        if self.dimension.is_some() && crate::keys::pressed(ui.ctx(), "pcb.dimension-delete") {
            operation = self.delete_dimension();
        }
        // A click on a dimension selects it, and a double-click opens its
        // value (with the tool, a click on its label). Otherwise the tool
        // picks, or the click selects what is under it, as a Layout click.
        if let Some(pick) = pick {
            let at = scene.viewport.clicked_at();
            // A quick third click (after the part's) counts as well.
            let double = ui.input(|i| {
                let primary = egui::PointerButton::Primary;
                i.pointer.button_double_clicked(primary) || i.pointer.button_triple_clicked(primary)
            });
            let on = self.anchor_pick.is_none()
                && at.is_some_and(|p| self.click_drawn_dimension(project, p, double));
            if !on && armed {
                if let Some(at) = at {
                    self.begin_pick();
                    let found = self
                        .target_at(project, scene, at, alt_held)
                        .map(|(target, _)| self.pick_target(project, &target));
                    self.take_pick(found);
                }
            } else if !on {
                // Every body under the pointer, nearest first: a kind the
                // selection filter leaves out passes the click on.
                let along = at.map_or_else(Vec::new, |p| scene.viewport.picks_at(p));
                let along: Vec<_> = along.iter().filter_map(|id| scene.source(*id)).collect();
                let picked = pick.and_then(|id| scene.source(id));
                if let Some(anchor) = self.anchor_pick {
                    let pad = picked
                        .into_iter()
                        .chain(along.iter().copied())
                        .find_map(|s| {
                            let (instance, pad) = (s.instance?, s.pad?);
                            (instance != anchor.instance
                                && self.board_pads.iter().any(|p| {
                                    p.placed.instance == instance
                                        && p.placed.pad.id == pad
                                        && p.placed.terminal.is_some()
                                }))
                            .then_some((instance, pad))
                        });
                    if let Some((instance, pad)) = pad {
                        operation = Some(anchor.place(instance, pad));
                        self.anchor_pick = None;
                    }
                } else if ui.input(|i| i.modifiers.shift || i.modifiers.command) {
                    // ⇧ or ⌘ adds the object, or takes it out, as in Layout.
                    let picks: Vec<_> = picked.into_iter().chain(along).collect();
                    self.toggle_picked(&picks, project);
                } else if scene.viewport.following() {
                    self.select_picked_following(picked, &along);
                } else {
                    let picks: Vec<_> = picked.into_iter().chain(along).collect();
                    self.select_picked(&picks);
                }
            }
        }
        let painter = ui.painter_at(rect);
        self.paint_tie_points(&painter, |p, layer| {
            let (lo, hi) = project.stackup.copper_span(layer)?;
            scene.viewport.to_screen([
                p[0],
                p[1],
                if layer == sparksmith_core::CopperLayer::Bottom {
                    lo
                } else {
                    hi
                },
            ])
        });
        self.paint_floorplan_3d(&painter, &scene.viewport, project);
        self.paint_datums(ui, &painter, &scene.viewport, engine, self.interface_shown);
        if self.layer_view().dimensions() || armed {
            self.paint_dimensions(ui, &painter, &scene.viewport, project, true);
        }
        let at = pointer.filter(|_| !armed && !moving);
        let room = crate::shell::canvas_clear(ui.ctx(), rect);
        self.hover_card_3d(ui, scene, engine, at, (rect, room));
        let fields = self.dimension_fields(ui, engine);
        operation.or(fields)
    }

    /// PCB 3D while a newer board model is made: the last model stays up,
    /// and the dimensions are drawn from the document, so an edited value
    /// shows at once, at the part's new place. Nothing is picked.
    pub fn board_3d_updating(&mut self, ui: &mut Ui, scene: &SceneController, engine: &Engine) {
        self.sync(engine);
        self.answered(ui.ctx(), engine);
        if let Some(rect) = scene.viewport.rect() {
            let painter = ui.painter_at(rect);
            self.paint_floorplan_3d(&painter, &scene.viewport, engine.project());
            self.paint_datums(ui, &painter, &scene.viewport, engine, self.interface_shown);
            if self.layer_view().dimensions() {
                self.paint_dimensions(ui, &painter, &scene.viewport, engine.project(), false);
            }
        }
    }

    /// Paint enabled per-layer floorplan overlays directly over the 3D peeling
    /// view at each layer's stackup Z height, with per-layer diagonal hatch
    /// angles (`peel_hatch = true`). Pure screen projection: zero 3D mesh rebuilds.
    pub(crate) fn paint_floorplan_3d(
        &self,
        painter: &egui::Painter,
        viewport: &Viewport,
        project: &Project,
    ) {
        if project.floorplan.is_empty() && project.blocks.is_empty() {
            return;
        }
        let proposal_preview = self.active_proposal_preview(project);
        let hovered = self.floorplan.effective_hovered_id();
        let selected = self.floorplan.selected.map(FloorplanSelection::id);
        for layer in project.stackup.layers().into_iter().rev() {
            if !self.floorplan_overlay_shown(layer) {
                continue;
            }
            let Some((lo, hi)) = project.stackup.copper_span(layer) else {
                continue;
            };
            let z_mm = if layer == sparksmith_core::CopperLayer::Bottom {
                lo
            } else {
                hi
            };
            let mut ctx = FloorplanPaintCtx::new(viewport, painter, z_mm);
            ctx.color_mode = self.floorplan.color_mode;
            ctx.peel_hatch = true;
            ctx.show_handles = false;
            ctx.show_power_tree = true;
            ctx.show_rough_parts = true;
            ctx.hovered = hovered;
            ctx.selected = selected;
            ctx.selected_block = self.block;
            ctx.proposal_preview = proposal_preview.as_ref();
            paint_floorplan_layer(project, layer, &ctx);
        }
    }
}
