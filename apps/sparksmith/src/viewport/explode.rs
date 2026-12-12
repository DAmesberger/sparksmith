//! The exploded view of PCB 3D (Beta.2 QA BUG-S4-06): the board's layers
//! drawn apart along z, so the stack reads layer by layer without hiding
//! any of it. A view setting, as the layer toggles are: each body's cached
//! mesh is moved by its layer's offset (a placed body's placement only) and
//! the view's scene is packed again from the moved meshes on a worker, so
//! drawing, picking, the selection and the markings all follow. Nothing of
//! the model is evaluated or rebuilt, the document is untouched, and the
//! as-built meshes are kept to explode again or fold back flat.
use super::{Viewport, display, model_scene};
use crate::layer_view::ViewLayer;
use crate::pcb_renderer::PdnHeatmapOverlay;
use sparksmith_core::geometry::Transform3;
use sparksmith_solidcraft::scene::Geometry;
use sparksmith_solidcraft::stack::{Slot, Stack};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

/// The gap between neighbouring layers at full explode, mm: wide enough
/// to see each layer's face between its neighbours on a 1.6 mm board.
pub const EXPLODE_GAP_MM: f64 = 3.0;

/// The explode state of a [`Viewport`].
#[derive(Default)]
pub(super) struct Explode {
    /// How far apart the layers are drawn, `0.0..=1.0` of [`EXPLODE_GAP_MM`].
    amount: f32,
    /// The shown model as built (flat), with its stack.
    as_built: Option<Arc<(Vec<Geometry>, Stack)>>,
    /// Counts models shown, so a late explode never lands on a newer one.
    version: u64,
    job: Option<Job>,
    /// The PDN heatmap as solved, for the flat board; published moved
    /// with its copper layer.
    heatmap: Option<PdnHeatmapOverlay>,
}

/// An exploded scene being packed off the UI thread.
struct Job {
    version: u64,
    amount: f32,
    result: Receiver<Result<model_scene::ModelScene, String>>,
}

/// Each layer's z offset at one explode amount on one stack.
pub(crate) struct Offsets {
    /// The stack's films and foils top to bottom (no bodies or vias).
    films: Vec<ViewLayer>,
    gap: f64,
    /// Half the laminate's height: a body above it stands on the top side.
    middle: f64,
}

impl Offsets {
    pub(crate) fn new(stack: &Stack, amount: f32) -> Self {
        let films = ViewLayer::stack(stack)
            .into_iter()
            .filter(|l| !matches!(l, ViewLayer::Bodies | ViewLayer::Markings | ViewLayer::Vias))
            .collect();
        let amount = if amount.is_finite() {
            amount.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let gap = if stack.dielectrics().is_empty() {
            0.0
        } else {
            f64::from(amount) * EXPLODE_GAP_MM
        };
        Self {
            films,
            gap,
            middle: stack.laminate() / 2.0,
        }
    }

    /// The offset of the `index`th film from the top: the stack spreads
    /// evenly about its middle.
    fn rank(&self, index: usize) -> f64 {
        let last = self.films.len().saturating_sub(1);
        (last as f64 / 2.0 - index as f64) * self.gap
    }

    /// The z offset of `layer`'s bodies; a component body (and its
    /// markings) on the side `up` says, beyond that side's outer film. The
    /// vias pass through every layer and stay where they are.
    pub(crate) fn of(&self, layer: ViewLayer, up: bool) -> f64 {
        if self.gap <= 0.0 || self.films.is_empty() {
            return 0.0;
        }
        match layer {
            ViewLayer::Bodies | ViewLayer::Markings if up => self.rank(0) + self.gap,
            ViewLayer::Bodies | ViewLayer::Markings => {
                self.rank(self.films.len().saturating_sub(1)) - self.gap
            }
            ViewLayer::Vias | ViewLayer::Substrate => 0.0,
            layer => self
                .films
                .iter()
                .position(|f| *f == layer)
                .map_or(0.0, |i| self.rank(i)),
        }
    }

    /// The z offset of one body.
    pub(crate) fn of_body(&self, g: &Geometry) -> f64 {
        self.of(
            ViewLayer::of_body(g),
            (g.min[2] + g.max[2]) / 2.0 >= self.middle,
        )
    }
}

/// `geometry` with each body moved by its layer's offset at `amount`;
/// unmoved bodies are shared clones.
pub(crate) fn exploded(geometry: &[Geometry], stack: &Stack, amount: f32) -> Vec<Geometry> {
    let offsets = Offsets::new(stack, amount);
    geometry
        .iter()
        .map(|g| {
            let dz = offsets.of_body(g);
            if dz == 0.0 {
                return g.clone();
            }
            let t = Transform3 {
                translation: [0.0, 0.0, dz],
                ..Transform3::IDENTITY
            };
            display::transformed(std::slice::from_ref(g), &t)
                .pop()
                .unwrap_or_else(|| g.clone())
        })
        .collect()
}

impl Viewport {
    /// How far apart the layers are drawn, `0.0..=1.0`.
    pub fn explode(&self) -> f32 {
        self.explode.amount
    }

    /// Draw the layers `amount` apart (`0.0` flat, `1.0` the full
    /// [`EXPLODE_GAP_MM`]). The as-built meshes are moved and packed again
    /// off the UI thread; the last scene stays up until then. Never
    /// rebuilds the model.
    pub fn set_explode(&mut self, amount: f32) {
        let amount = if amount.is_finite() {
            amount.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.explode.amount == amount {
            return;
        }
        self.explode.amount = amount;
        self.publish_heatmap();
        self.start_explode();
    }

    /// A new model to show as built: kept flat for later explodes, and
    /// exploded at once if the view is.
    pub(super) fn keep_as_built(&mut self, geometry: &[Geometry], stack: &Stack) {
        self.explode.as_built = Some(Arc::new((geometry.to_vec(), stack.clone())));
        self.explode.version = self.explode.version.wrapping_add(1);
        self.explode.job = None;
    }

    /// Whether the shown model must be exploded after it is shown flat.
    pub(super) fn explodes(&self) -> bool {
        self.explode.amount > 0.0
    }

    /// Start packing the exploded scene, unless one is running (it starts
    /// again when it lands, for the amount then).
    pub(super) fn start_explode(&mut self) {
        if self.explode.job.is_some() {
            return;
        }
        let Some(as_built) = self.explode.as_built.clone() else {
            return;
        };
        let amount = self.explode.amount;
        let (send, result) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("pcb-3d-explode".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let (geometry, stack) = &*as_built;
                let moved = exploded(geometry, stack, amount);
                let _ = send.send(model_scene::build(moved, stack));
            }));
        if spawned.is_ok() {
            self.explode.job = Some(Job {
                version: self.explode.version,
                amount,
                result,
            });
        }
    }

    /// Show a finished exploded scene if it is still current; whether one
    /// is due.
    pub(super) fn receive_explode(&mut self) -> bool {
        let Some(job) = &self.explode.job else {
            return false;
        };
        let (version, amount) = (job.version, job.amount);
        match job.result.try_recv() {
            Ok(result) => {
                self.explode.job = None;
                if version != self.explode.version {
                    return false;
                }
                if let Ok(scene) = result {
                    self.install_model(scene, false);
                }
                if amount != self.explode.amount {
                    self.start_explode();
                    return true;
                }
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.explode.job = None;
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
        }
    }

    /// Show the PDN heatmap `overlay` (solved on the flat board), moved
    /// with its copper layer while the view is exploded.
    pub(super) fn keep_heatmap(&mut self, overlay: Option<PdnHeatmapOverlay>) {
        self.explode.heatmap = overlay;
        self.publish_heatmap();
    }

    fn publish_heatmap(&mut self) {
        let shown = self.explode.heatmap.clone().map(|mut overlay| {
            let dz = self
                .explode
                .as_built
                .as_ref()
                .map_or(0.0, |b| heatmap_offset(&b.1, self.explode.amount, &overlay));
            overlay.layer_z_min += dz as f32;
            overlay.layer_z_max += dz as f32;
            overlay
        });
        self.publish_pdn_heatmap(shown);
    }
}

/// The z offset of the copper layer the heatmap `overlay`'s band lies on:
/// the foil it overlaps most.
fn heatmap_offset(stack: &Stack, amount: f32, overlay: &PdnHeatmapOverlay) -> f64 {
    let (low, high) = (
        f64::from(overlay.layer_z_min),
        f64::from(overlay.layer_z_max),
    );
    let foil = stack
        .slots()
        .iter()
        .filter_map(|(slot, span)| match slot {
            Slot::Copper(layer) => Some((*layer, span[1].min(high) - span[0].max(low))),
            _ => None,
        })
        .filter(|(_, overlap)| *overlap > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(layer, _)| layer);
    foil.map_or(0.0, |layer| {
        Offsets::new(stack, amount).of(ViewLayer::Copper(layer), true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_solidcraft::material::BodyKind;

    /// Beta.2 QA BUG-S4-06: the explode moves each layer's bodies apart in
    /// z by its place in the stack, top layers up and bottom down, the
    /// components beyond their side's outer film, and changes nothing else:
    /// same bodies, same identities, same shapes. Folded back to zero it
    /// is the flat board again.
    #[test]
    fn explode_moves_each_layer_apart_and_nothing_else() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let project = crate::model_scene::tests::demo_project()?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let flat = &model.geometry;
        let moved = exploded(flat, &model.stack, 1.0);
        assert_eq!(moved.len(), flat.len());
        let offsets = Offsets::new(&model.stack, 1.0);
        let mut seen = std::collections::BTreeMap::<ViewLayer, f64>::new();
        for (a, b) in flat.iter().zip(&moved) {
            assert_eq!((a.item, a.kind, a.layer), (b.item, b.kind, b.layer));
            let dz = b.min[2] - a.min[2];
            assert!((dz - offsets.of_body(a)).abs() < 1e-9, "{:?}", a.kind);
            for k in 0..2 {
                assert!((b.min[k] - a.min[k]).abs() < 1e-9 && (b.max[k] - a.max[k]).abs() < 1e-9);
            }
            assert!(((b.max[2] - b.min[2]) - (a.max[2] - a.min[2])).abs() < 1e-9);
            if a.kind != BodyKind::PackageBody {
                seen.insert(ViewLayer::of_body(a), dz);
            }
        }
        let top = seen
            .get(&ViewLayer::Copper(sparksmith_core::CopperLayer::Top))
            .copied()
            .ok_or("the demo has no top copper")?;
        let lowest = seen
            .iter()
            .filter(|(l, _)| {
                !matches!(l, ViewLayer::Bodies | ViewLayer::Markings | ViewLayer::Vias)
            })
            .map(|(_, dz)| *dz)
            .fold(f64::INFINITY, f64::min);
        assert!(
            top > 0.0 && lowest < 0.0,
            "top copper {top}, lowest film {lowest}"
        );
        assert!(
            top - lowest >= EXPLODE_GAP_MM,
            "the stack spreads a gap apart at least"
        );
        assert_eq!(seen.get(&ViewLayer::Vias).copied().unwrap_or(0.0), 0.0);
        let back = exploded(flat, &model.stack, 0.0);
        for (a, b) in flat.iter().zip(&back) {
            assert_eq!(a.min, b.min);
            assert!(
                Arc::ptr_eq(&a.mesh, &b.mesh),
                "flat shares the as-built meshes"
            );
        }
        Ok(())
    }

    /// The view explodes off the UI thread from the meshes it holds and
    /// folds back flat, the model's bodies never rebuilt: same body count
    /// and identities, bounds taller while exploded and as built after.
    #[test]
    fn the_view_explodes_and_folds_back_without_a_rebuild() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = super::super::tests::demo()?;
        let flat = viewport.scene_bounds();
        let count = viewport.shown_model().map(|m| m.geometry.len());
        let wait = |v: &mut Viewport| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while v.receive_explode() {
                if std::time::Instant::now() > deadline {
                    return Err::<(), Box<dyn std::error::Error>>("explode never landed".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(())
        };
        viewport.set_explode(1.0);
        wait(&mut viewport)?;
        let open = viewport.scene_bounds();
        assert_eq!(viewport.shown_model().map(|m| m.geometry.len()), count);
        assert!(
            open.max.z - open.min.z > flat.max.z - flat.min.z + EXPLODE_GAP_MM,
            "exploded {open:?} flat {flat:?}"
        );
        viewport.set_explode(0.0);
        wait(&mut viewport)?;
        let back = viewport.scene_bounds();
        assert!((back.min.z - flat.min.z).abs() < 1e-6 && (back.max.z - flat.max.z).abs() < 1e-6);
        Ok(())
    }
}
