//! Solidcraft's GPU renderer and camera over cached geometry. Solidcraft's full
//! navigation handler is private to its app, so [`Viewport::navigate`]
//! reproduces its default bindings (Fusion, two-finger panning on): two
//! fingers pan, Shift+two fingers orbit, a pinch or the wheel zooms toward
//! the point under the pointer, middle-drag pans, right-drag and Shift+middle
//! orbit about the surface under the pointer, Space+drag pans, Cmd/Ctrl+drag
//! on empty space orbits, the arrows turn the view and a middle double-click
//! fits (see [`crate::navigation`]).
//!
//! The model is drawn through Solidcraft's PBR path with its opt-in product
//! look (a studio environment reflected and lighting from all around, clear
//! coats, procedural patterns, ambient occlusion, PBR Neutral tone mapping
//! and dither) and the direct lights in [`crate::lighting`]. The studio is
//! baked once on a worker thread and installed into the renderer, so the
//! window never waits for it. Three slots are published separately so each change
//! uploads only what it touches: the model's PBR vertices (`slot`: a new
//! model, moved in without a copy, or a change of the [`LayerView`], whose
//! shown layers are packed again off the UI thread), shadows (`sketch_slot`:
//! theme, side or layers) and the selection (`hl_slot`: cached flat blocks
//! recoloured, hidden layers' blocks left out). Layer visibility is display
//! state: it never rebuilds the model's geometry, and picking skips hidden
//! layers. Adaptive
//! supersampling follows Solidcraft's viewport `supersampling` and
//! `view_settled` (MIT, revision 4f3ac07; see ATTRIBUTION.md).
use crate::layer_view::{LayerView, ViewLayer};
use crate::lighting::{self, StudioBackdrop, ToneMapMode};
use crate::model_scene::{self, ModelScene, ShadowVertex, next_key};
use crate::pcb_renderer::{
    PcbFrame, PcbRenderer, PcbScene, PcbSlot, PcbViewportCallback, PdnHeatmapOverlay,
    PdnHeatmapSlot, StudioEnvironment, StudioPreset,
};
use solidcraft_viewport_egui::ViewportCallback;
use solidcraft_viewport_gpu::view::{self as gpu, Frame, GpuScene, GpuTarget, Palette, SceneSlot};
use sparksmith_solidcraft::{
    geom::{Aabb3, Vec3, prelude::*},
    scene::{Geometry, Place},
    viewport::Camera,
};
use sparksmith_ui::theme;
use std::hash::{Hash, Hasher};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

/// Vertical field of view: a gentle perspective, as a product photograph.
const FIELD_OF_VIEW: f64 = 0.5;
/// Share of the view a fitted model leaves free at its widest edge.
const FIT_MARGIN: f64 = 0.08;
/// How long the view holds still before it is drawn supersampled (s).
const SETTLE: f64 = 0.25;
const SUPERSAMPLE: f32 = 2.0;
/// Selection fill opacity over the lit model.
const HIGHLIGHT_ALPHA: u8 = 110;
/// The selected object's tint over the model, stronger than its net's
/// ([`HIGHLIGHT_ALPHA`]) as Solidcraft's selection is than its pre-highlight.
const SELECTED_ALPHA: u8 = 215;
/// A selected object smaller than this on screen (points) also gets a
/// ring: a via or a small pad reads as selected at any zoom, also where
/// the mask covers its tint.
const SMALL_SELECTION_PT: f64 = 24.0;
/// The ring's least radius and its stroke (points).
const RING_RADIUS_PT: f64 = 9.0;
const RING_STROKE_PT: f32 = 2.0;
/// Peak shadow opacity on light and dark backgrounds (Solidcraft's values).
const SHADOW_ALPHA: [f32; 2] = [80.0, 150.0];
/// Peak opacity of the contact shadows under parts, on light and dark
/// backgrounds: darker than the ground shadow, so a part reads as standing
/// on the board rather than above it.
const CONTACT_ALPHA: [f32; 2] = [140.0, 190.0];
/// Ambient occlusion samples per pixel for a still and a moving view
/// (Solidcraft's `AO_SAMPLES` and `AO_SAMPLES_MOVING`).
const AO_SAMPLES: [u32; 2] = [32, 8];

/// What the shadow slot was last built for: dark theme, seen from below,
/// and which shadows the layers allow ([`ShadowLayers`]).
type ShadowView = (bool, bool, ShadowLayers);

/// The shadows the shown layers leave: the ground shadow while any of the
/// laminate shows (a package preview, with none, always), and the contact shadows of each side's packages with the bodies and a
/// surface under them on that side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShadowLayers {
    ground: bool,
    top: bool,
    bottom: bool,
}

impl ShadowLayers {
    /// `stack` is the model's (`None` before there is one).
    fn of(view: &LayerView, stack: Option<&sparksmith_solidcraft::stack::Stack>) -> Self {
        use sparksmith_core::Layer;
        let board = match stack {
            Some(stack) if !stack.dielectrics().is_empty() => view.shows_laminate(stack),
            _ => view.visible(ViewLayer::Substrate),
        };
        let bodies = view.visible(ViewLayer::Bodies);
        let side = |side| bodies && (board || view.visible(ViewLayer::Mask(side)));
        Self {
            ground: board,
            top: side(Layer::Top),
            bottom: side(Layer::Bottom),
        }
    }

    /// Following the net, the packages are see-through: they cast no
    /// contact shadow, which would darken the net under them. The ground
    /// shadow stays.
    fn following(self, following: bool) -> Self {
        Self {
            top: self.top && !following,
            bottom: self.bottom && !following,
            ..self
        }
    }
}

/// A PBR repack running off the UI thread: the model generation and layer
/// view it is for.
struct Repack {
    generation: u64,
    layers: LayerView,
    fade: Option<Arc<model_scene::Fade>>,
    result: Receiver<Result<(GpuScene, PcbScene), String>>,
}

pub struct Viewport {
    model: Option<ModelScene>,
    /// Counts models shown, so a late repack never lands on a newer one.
    generation: u64,
    repack: Option<Repack>,
    bounds: Aabb3,
    highlighted: Vec<u64>,
    /// The selected object's pick identities among `highlighted`, drawn in
    /// the strong selection tint (the rest are its net's).
    selected: Vec<u64>,
    /// Ring group per `selected` pick identity: bodies and pads of the same
    /// selected part share one group so selection rings measure the whole
    /// part instead of ringing every pad individually. Empty means each
    /// selected pick identity is its own ring group.
    selected_groups: Vec<u64>,
    /// The model-space bounds of each selected object on a shown layer,
    /// which the selection rings project each frame: made once per
    /// selection, model and layers ([`Self::forget_rings`]), never per
    /// frame, so an orbit with thousands selected stays linear.
    ring_boxes: std::cell::OnceCell<Vec<Aabb3>>,
    slot: SceneSlot,
    key: u64,
    pcb_slot: PcbSlot,
    pcb_key: u64,
    pdn_heatmap_slot: PdnHeatmapSlot,
    pdn_heatmap_key: u64,
    assembly_overlay_slot: SceneSlot,
    assembly_overlay_key: u64,
    sketch_key: u64,
    sketch_slot: SceneSlot,
    hl_slot: SceneSlot,
    hl_key: u64,
    empty: SceneSlot,
    shadow_view: Option<ShadowView>,
    /// The view's hash and when it last changed.
    settle: (u64, f64),
    camera: Camera,
    /// Width over height of the last drawn view.
    aspect: f64,
    /// Fit again once the view's shape is known (the next draw).
    fit_pending: bool,
    /// While an orbit runs: the point it turns about (none: the target).
    pivot: Option<Option<Vec3>>,
    /// Two-finger scrolling across frames.
    trackpad: crate::navigation::Trackpad,
    /// The view has the keyboard focus.
    focused: bool,
    /// What the left button's drag does, chosen when it was pressed.
    primary_nav: Option<NavMode>,
    /// The right button is past being a click and orbits.
    right_drag: bool,
    /// The left button's press is past being a click and pans or orbits.
    primary_drag: bool,
    /// Space is held for panning: it went down while no field had the
    /// keyboard and is still down. A space typed into a field never pans,
    /// even when the field's text arrives without the key's release (as
    /// synthetic typing sends it), which would leave egui's key down.
    space_held: bool,
    /// The last click was the middle button's (a middle double-click fits).
    middle_clicked: bool,
    /// The layers drawn and picked.
    layers: LayerView,
    /// Rigid display transform of the shown model (the Component 3D
    /// placement and its drag preview), applied to cached meshes
    /// ([`display`]); never a rebuild.
    display: sparksmith_core::geometry::Transform3,
    /// The shown model's own bounds, before the display transform.
    model_bounds: Aabb3,
    /// The display-only overlay (lands, seating plane) in the preview slot.
    overlay_bounds: Aabb3,
    /// The display transform was not applied: too many triangles to repack.
    display_limited: bool,
    pv_key: u64,
    pv_slot: SceneSlot,
    /// Component 3D marking decals ([`decals`]).
    decals: decals::Decals,
    /// Where the view was last drawn.
    rect: Option<egui::Rect>,
    /// The left button went down on the navigation cube ([`nav_cube`]):
    /// where, and whether it has dragged (an orbit) since. The press point
    /// is kept, as egui forgets it on the release frame.
    cube_press: Option<(egui::Pos2, bool)>,
    /// Whether this view shows the navigation cube (PCB 3D).
    cube: bool,
    /// The Realistic look (the product look: studio, reflections and the
    /// materials' graphs), else Solidcraft's Standard modelling look. A view
    /// preference, on by default.
    realistic: bool,
    /// Switchable 3D studio floor / backdrop mode (`Dark CAD`, `Studio Light`,
    /// `Studio Dark`).
    backdrop: StudioBackdrop,
    /// Active 256³ studio IBL lighting preset (`MacroTent`, `Contrast`,
    /// `Product`, `Soft`).
    studio_preset: StudioPreset,
    /// Active fullscreen HDR tone mapper (AgX Studio default; strictly no DoF blur).
    tonemap: ToneMapMode,
    /// What a tool highlights under the pointer, with its block of the
    /// selection layer ([`surface`]).
    hovered: Option<(surface::Hovered, gpu::SceneBlock)>,
    /// Where the last click that picked landed (screen points).
    clicked_at: Option<egui::Pos2>,
    /// Follow the net: a view preference, off by default ([`follow`]).
    follow: bool,
    /// Selectable HDR self-emissive metallic highlight glow preset for
    /// Follow-the-Net X-Ray mode (zero geometry rebuild on switch).
    follow_net_glow: crate::pcb_renderer::FollowNetGlowPreset,
    /// The pick identities the follow-the-net look keeps solid (the
    /// selected net's bodies), whether or not it is on.
    focus: Vec<u64>,
    /// The follow-the-net look drawn now: on, with a focus.
    fade: Option<Arc<model_scene::Fade>>,
    /// The exploded view: how far apart the layers are drawn ([`explode`]).
    explode: explode::Explode,
}

impl Viewport {
    pub fn new(
        rs: &egui_wgpu::RenderState,
        ctx: &egui::Context,
        settings: &sparksmith_io::settings::Viewport3dSettings,
    ) -> Self {
        let window = GpuTarget {
            format: rs.target_format,
            depth: None,
            samples: 1,
            tess: false,
            oit: false,
            edges: false,
        };
        let scene = GpuTarget {
            depth: Some(egui_wgpu::wgpu::TextureFormat::Depth32Float),
            ..window
        };
        // Bodies come meshed (no GPU plan evaluation); GPU errors no scope
        // catches are logged by the viewport.
        solidcraft_viewport_egui::install(rs, scene, window, false, false, |_| {});
        rs.renderer
            .write()
            .callback_resources
            .insert(PcbRenderer::new_for_adapter(
                &rs.adapter,
                &rs.device,
                &rs.queue,
                rs.target_format,
            ));
        let (backdrop, studio_preset) = resolve_viewport_3d_settings(settings);
        Self::bake_studio(rs, ctx, studio_preset);
        let mut viewport = Self::detached();
        viewport.backdrop = backdrop;
        viewport.studio_preset = studio_preset;
        viewport
    }

    /// Bake all studio IBL presets on a worker thread (`initial` first so the
    /// active studio lands in ~40 ms, followed by the other presets so live
    /// preset switching is instantaneous).
    fn bake_studio(rs: &egui_wgpu::RenderState, ctx: &egui::Context, initial: StudioPreset) {
        let (rs, ctx) = (rs.clone(), ctx.clone());
        let spawned = std::thread::Builder::new()
            .name("pcb-3d-studio".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut order = Vec::with_capacity(StudioPreset::ALL.len());
                order.push(initial);
                for preset in StudioPreset::ALL {
                    if preset != initial {
                        order.push(preset);
                    }
                }
                for preset in order {
                    let env = StudioEnvironment::cached(preset);
                    let mut renderer = rs.renderer.write();
                    if let Some(r) = renderer.callback_resources.get_mut::<PcbRenderer>() {
                        r.set_studio_environment(&rs.device, &rs.queue, &env);
                    }
                    drop(renderer);
                    ctx.request_repaint();
                }
            }));
        if let Err(error) = spawned {
            eprintln!("sparksmith: the 3D studio was not baked: {error}");
        }
    }

    /// Whether the view draws the Realistic look.
    pub fn realistic(&self) -> bool {
        self.realistic
    }

    /// Active 3D studio floor / backdrop mode.
    pub fn backdrop(&self) -> StudioBackdrop {
        self.backdrop
    }

    /// Switch the 3D studio floor / backdrop mode (display-only; never rebuilds
    /// board geometry).
    pub fn set_backdrop(&mut self, mode: StudioBackdrop) {
        if self.backdrop == mode {
            return;
        }
        self.backdrop = mode;
        self.shadow_view = None;
        self.publish_shadows();
    }

    /// Active 256³ studio IBL lighting preset.
    pub fn studio_preset(&self) -> StudioPreset {
        self.studio_preset
    }

    /// Switch the active studio IBL preset (display-only; never rebuilds
    /// board geometry).
    pub fn set_studio_preset(&mut self, preset: StudioPreset) {
        self.studio_preset = preset;
    }

    /// Active `(backdrop, studio_preset)` encoded for `UserSettings::viewport_3d`
    /// (`settings.json`).
    pub fn viewport_3d_settings(&self) -> sparksmith_io::settings::Viewport3dSettings {
        sparksmith_io::settings::Viewport3dSettings {
            backdrop: self.backdrop.slug().to_owned(),
            studio_preset: self.studio_preset.slug().to_owned(),
        }
    }

    /// Set the HDR tone mapper (defaults to [`ToneMapMode::AgXStudio`]).
    #[allow(dead_code)]
    pub fn set_tonemap(&mut self, mode: ToneMapMode) {
        self.tonemap = mode;
    }

    /// Draw the Realistic look or Solidcraft's Standard one. The frame's
    /// look changes, and the model's stream is packed again from the cached
    /// meshes with or without its materials ([`Self::publish_stream`]): no
    /// geometry is rebuilt.
    pub fn set_realistic(&mut self, on: bool) {
        if self.realistic == on {
            return;
        }
        self.realistic = on;
        self.shadow_view = None;
        self.publish_shadows();
        self.publish_highlight();
        if self.model.is_some() {
            self.start_repack();
        }
    }

    /// The viewport's state without a GPU (the renderer is installed by
    /// [`Viewport::new`]).
    pub(crate) fn detached() -> Self {
        let camera = Camera {
            fov: FIELD_OF_VIEW,
            ..Camera::default()
        };
        let mut result = Self {
            model: None,
            generation: 0,
            repack: None,
            bounds: Self::initial_bounds(),
            highlighted: vec![],
            selected: vec![],
            selected_groups: vec![],
            ring_boxes: Default::default(),
            slot: Arc::new(Mutex::new(None)),
            key: next_key(),
            pcb_slot: Arc::new(Mutex::new(None)),
            pcb_key: next_key(),
            pdn_heatmap_slot: Arc::new(Mutex::new(None)),
            pdn_heatmap_key: 0,
            assembly_overlay_slot: Arc::new(Mutex::new(None)),
            assembly_overlay_key: 0,
            sketch_slot: Arc::new(Mutex::new(None)),
            sketch_key: next_key(),
            hl_slot: Arc::new(Mutex::new(None)),
            hl_key: next_key(),
            empty: Arc::new(Mutex::new(None)),
            shadow_view: None,
            settle: (0, 0.0),
            camera,
            aspect: 1.6,
            fit_pending: false,
            pivot: None,
            trackpad: Default::default(),
            focused: false,
            primary_nav: None,
            right_drag: false,
            primary_drag: false,
            space_held: false,
            middle_clicked: false,
            layers: LayerView::default(),
            display: sparksmith_core::geometry::Transform3::IDENTITY,
            model_bounds: Self::initial_bounds(),
            overlay_bounds: Aabb3::EMPTY,
            display_limited: false,
            pv_key: 0,
            pv_slot: Arc::new(Mutex::new(None)),
            decals: Default::default(),
            rect: None,
            cube_press: None,
            cube: false,
            realistic: true,
            backdrop: StudioBackdrop::StudioLight,
            studio_preset: StudioBackdrop::StudioLight.default_studio(),
            tonemap: ToneMapMode::AgXStudio,
            hovered: None,
            clicked_at: None,
            follow: false,
            follow_net_glow: crate::pcb_renderer::FollowNetGlowPreset::default(),
            focus: Vec::new(),
            fade: None,
            explode: Default::default(),
        };
        result.fit();
        result
    }

    /// A placeholder until the first model arrives, which is fitted again.
    fn initial_bounds() -> Aabb3 {
        Aabb3 {
            min: Vec3::new(0.0, 0.0, -0.1),
            max: Vec3::new(40.0, 30.0, 1.7),
        }
    }

    /// The camera the view is drawn with.
    pub fn camera(&self) -> Camera {
        self.camera
    }

    /// Whether a 3D model is currently loaded into the viewport.
    pub(crate) fn has_model(&self) -> bool {
        self.model.is_some()
    }

    /// Whether a background layer repack is still running.
    pub(crate) fn is_repacking(&self) -> bool {
        self.repack.is_some()
    }

    /// The bounds of the currently loaded 3D scene.
    pub(crate) fn scene_bounds(&self) -> Aabb3 {
        self.bounds
    }

    /// The loaded PCB stackup, if a 3D model is present.
    pub(crate) fn stack(&self) -> Option<&sparksmith_solidcraft::stack::Stack> {
        self.model.as_ref().map(|m| &m.stack)
    }

    /// Show the view from `camera` (a framing kept from earlier).
    pub fn set_camera(&mut self, camera: Camera) {
        self.camera = camera;
        self.fit_pending = false;
    }

    /// Fit the model to the view now, and again on the next draw, when the
    /// view's shape is known.
    pub fn fit(&mut self) {
        self.fit_to(self.aspect);
        self.fit_pending = true;
    }

    /// Frame the bounds' eight corners inside both the vertical and the
    /// horizontal field of view, with [`FIT_MARGIN`] to spare.
    pub(crate) fn fit_to(&mut self, aspect: f64) {
        let b = self.bounds;
        if b.is_empty() || !b.min.is_finite() || !b.max.is_finite() {
            return;
        }
        let aspect = if aspect.is_finite() && aspect > 1e-3 {
            aspect
        } else {
            1.0
        };
        self.camera.target = b.center();
        let (right, up, back) = self.camera.basis();
        let keep = 1.0 - FIT_MARGIN;
        let corners = (0..8).map(|k| {
            Vec3::new(
                if k & 1 == 0 { b.min.x } else { b.max.x },
                if k & 2 == 0 { b.min.y } else { b.max.y },
                if k & 4 == 0 { b.min.z } else { b.max.z },
            ) - b.center()
        });
        if self.camera.fov > 0.0 {
            let vertical = (self.camera.fov * 0.5).tan() * keep;
            let horizontal = vertical * aspect;
            let distance = corners
                .map(|v| {
                    let toward = v.dot(back);
                    (toward + v.dot(right).abs() / horizontal)
                        .max(toward + v.dot(up).abs() / vertical)
                })
                .fold(1e-3, f64::max);
            self.camera.distance = distance;
        } else {
            // Solidcraft's parallel view shows 0.4 × distance above the centre.
            let half = corners
                .map(|v| (v.dot(up).abs() / keep).max(v.dot(right).abs() / (aspect * keep)))
                .fold(1e-3, f64::max);
            self.camera.distance = half / 0.4;
        }
    }

    /// Show a model built on the worker. Its PBR bytes move into the slot.
    /// A model of another size (the board made wider) that would leave the
    /// view where the last one was framed in it is fitted again; any other
    /// new model keeps the camera, and nothing else moves it.
    pub fn set_model(&mut self, model: ModelScene) {
        // Kept as built for the exploded view, which is packed from it.
        self.keep_as_built(&model.geometry, &model.stack);
        self.install_model(model, true);
        if self.explodes() {
            self.start_explode();
        }
    }

    /// Show `model` (as built, or the exploded view's packing of it); a
    /// model of another size is fitted again only when `may_fit`.
    pub(super) fn install_model(&mut self, mut model: ModelScene, may_fit: bool) {
        let board = may_fit
            && self.model.is_some()
            && self.display == sparksmith_core::geometry::Transform3::IDENTITY;
        let framed = board && self.frames(&self.bounds);
        let before = self.model_bounds;
        if !model.bounds.is_empty() {
            self.model_bounds = model.bounds;
        }
        let mut stream = std::mem::take(&mut model.stream);
        let mut pcb = std::mem::take(&mut model.pcb);
        // Built with every layer. The material stream cannot drop runs in
        // place: another view shows plain faces until its repack lands.
        let every_layer = self.layers == LayerView::default();
        if !every_layer {
            model_scene::keep_visible(&mut stream.tris, &model.runs, &self.layers);
            pcb = PcbScene::default();
        }
        // The follow-the-net look is packed again too; the model shows as
        // built until then.
        let as_built = every_layer && self.fade.is_none();
        self.model = Some(model);
        // Its bodies are new: a hover over the last model's is gone.
        self.hovered = None;
        self.forget_rings();
        self.generation = self.generation.wrapping_add(1);
        self.repack = None;
        self.publish_stream(stream, pcb);
        if !as_built {
            self.start_repack();
        }
        self.shadow_view = None;
        // A new model is shown as built; the Part view sets its placement
        // transform again before drawing.
        self.display = sparksmith_core::geometry::Transform3::IDENTITY;
        self.refresh_bounds();
        if framed && self.model_bounds != before && !self.frames(&self.bounds) {
            self.fit();
        }
        self.publish_shadows();
        self.publish_highlight();
        self.model_changed_decals();
    }

    /// Whether every corner of `b` is inside the view, in the view's last
    /// shape.
    fn frames(&self, b: &Aabb3) -> bool {
        if b.is_empty() || !b.min.is_finite() || !b.max.is_finite() {
            return false;
        }
        let aspect = if self.aspect.is_finite() && self.aspect > 1e-3 {
            self.aspect
        } else {
            1.0
        };
        let (w, h) = (1000.0 * aspect, 1000.0);
        let radius = b.diagonal().max(self.bounds.diagonal());
        (0..8).all(|k| {
            let p = Vec3::new(
                if k & 1 == 0 { b.min.x } else { b.max.x },
                if k & 2 == 0 { b.min.y } else { b.max.y },
                if k & 4 == 0 { b.min.z } else { b.max.z },
            );
            self.camera
                .to_screen(p, w, h, radius)
                .is_some_and(|(x, y, _)| (0.0..=w).contains(&x) && (0.0..=h).contains(&y))
        })
    }

    #[cfg(test)]
    /// The layers drawn and picked.
    pub fn layers(&self) -> &LayerView {
        &self.layers
    }

    #[cfg(test)]
    /// Show or hide the whole laminate: every dielectric of the model's
    /// stack ([`LayerView::set_laminate`]).
    pub fn set_laminate(&mut self, visible: bool) {
        // Without a model there is no laminate to show or hide.
        let Some(stack) = self.model.as_ref().map(|m| m.stack.clone()) else {
            return;
        };
        let mut layers = self.layers.clone();
        layers.set_laminate(&stack, visible);
        self.set_layers(layers);
    }

    #[cfg(test)]
    /// Show or hide one layer ([`Viewport::set_layers`]).
    pub fn set_layer(&mut self, layer: ViewLayer, visible: bool) {
        if self.layers.visible(layer) != visible {
            let mut layers = self.layers.clone();
            layers.set(layer, visible);
            self.set_layers(layers);
        }
    }

    /// Draw and pick only the layers `layers` shows. Shadows and selection
    /// change at once; the model's shown bodies are packed again on a
    /// background thread from the cached meshes (nothing is rebuilt), and
    /// the last vertices stay up until then.
    pub fn set_layers(&mut self, layers: LayerView) {
        if self.layers == layers {
            return;
        }
        self.layers = layers;
        self.forget_rings();
        // X-ray draws the copper see-through: the same repack.
        self.fade = self.wanted_fade();
        self.publish_shadows();
        self.publish_highlight();
        self.start_repack();
    }

    /// Pack the shown layers of the model again from its cached meshes on a
    /// background thread; [`Self::receive_repack`] publishes the result with
    /// the instanced meshes. The last published vertices stay up until then.
    pub(super) fn start_repack(&mut self) {
        let Some(model) = &self.model else {
            return;
        };
        let layers = self.layers.clone();
        let (geometry, decals) = if self.display == sparksmith_core::geometry::Transform3::IDENTITY
        {
            (model.geometry.clone(), self.decals.geometry.clone())
        } else {
            (
                display::transformed(&model.geometry, &self.display),
                display::transformed(&self.decals.geometry, &self.display),
            )
        };
        let (send, result) = mpsc::channel();
        let view = layers.clone();
        let stack = model.stack.clone();
        let translucent = model.translucent.clone();
        let display = self.display_place();
        let fade = self.fade.clone();
        let look = fade.clone();
        let spawned = std::thread::Builder::new()
            .name("pcb-3d-repack".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let packed =
                    model_scene::pack_faded(&geometry, &decals, &view, &stack, look.as_deref())
                        .map(|(mut scene, pcb, _)| {
                            model_scene::pack_translucent_bodies(
                                &mut scene,
                                &translucent,
                                display.as_ref(),
                                look.as_deref(),
                            );
                            (scene, pcb)
                        });
                let _ = send.send(packed);
            }));
        self.repack = match spawned {
            Ok(_) => Some(Repack {
                generation: self.generation,
                layers,
                fade,
                result,
            }),
            Err(_) => None,
        };
    }

    /// Take a finished repack if it is still current; whether one is due.
    pub(crate) fn receive_repack(&mut self) -> bool {
        let Some(repack) = &self.repack else {
            return false;
        };
        match repack.result.try_recv() {
            Ok(Ok((stream, pcb)))
                if repack.generation == self.generation
                    && repack.layers == self.layers
                    && repack.fade == self.fade =>
            {
                self.repack = None;
                self.publish_stream(stream, pcb);
                false
            }
            Ok(_) | Err(mpsc::TryRecvError::Disconnected) => {
                self.repack = None;
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
        }
    }

    fn publish(slot: &SceneSlot, key: &mut u64, scene: GpuScene) {
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(scene);
            *key = next_key();
        }
    }

    /// Publish the model's opaque vertices and material stream `stream` with
    /// its placed bodies drawn instanced: the shown layers' definition meshes
    /// (the same shared triangles each time, so their GPU buffers are kept)
    /// at their placements under the display transform.
    ///
    /// The Standard look draws every face in its plain colour, lit by
    /// Solidcraft's modelling light; the materials (metals, coats,
    /// patterns) are the Realistic look's. Without its studio a metal
    /// reflects nothing but the few fixed lights of Solidcraft's default
    /// material preview, and a face turned from them has no light at all:
    /// header pins read dark brown and two of the board's edges black. So
    /// the Standard look publishes the stream without its materials.
    fn publish_pcb(slot: &PcbSlot, key: &mut u64, pcb: PcbScene) {
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(pcb);
            *key = next_key();
        }
    }

    fn publish_stream(&mut self, mut stream: GpuScene, mut pcb: PcbScene) {
        stream.instanced = self.instanced(&mut stream, &mut pcb);
        if pcb.copper_relief.is_none() {
            pcb.copper_relief = self.model.as_ref().map(|m| Arc::clone(&m.copper_relief));
        }
        if !self.realistic {
            pcb = PcbScene::default();
        }
        Self::publish(&self.slot, &mut self.key, stream);
        Self::publish_pcb(&self.pcb_slot, &mut self.pcb_key, pcb);
    }

    /// The display transform as a placement, or `None` for none.
    fn display_place(&self) -> Option<Place> {
        let t = &self.display;
        (*t != sparksmith_core::geometry::Transform3::IDENTITY).then(|| {
            Place(std::array::from_fn(|r| {
                [
                    t.rotation[r][0],
                    t.rotation[r][1],
                    t.rotation[r][2],
                    t.translation[r],
                ]
            }))
        })
    }

    /// The shown layers' instanced meshes, in the colours of `scene`'s palette
    /// (the model's are in it by [`model_scene::palette_of`]; decals' join it).
    fn instanced(&self, scene: &mut GpuScene, pcb: &mut PcbScene) -> Vec<gpu::InstancedMesh> {
        let Some(model) = &self.model else {
            return Vec::new();
        };
        let display = self.display_place();
        let shown = |i: &&model_scene::Instanced| self.layers.draws(i.layer);
        let mut out = Vec::new();
        if let Some(fade) = self.fade.as_deref() {
            for i in model.instanced.iter().filter(shown) {
                out.extend(i.split(scene, pcb, &model.geometry, display.as_ref(), fade));
            }
            for i in self.decals.meshes.iter().filter(shown) {
                out.extend(i.split(scene, pcb, &self.decals.geometry, display.as_ref(), fade));
            }
            return out;
        }
        for i in model.instanced.iter().filter(shown) {
            let mesh = match display {
                // Unmoved: the placements as built, without a pass over them.
                None => i.mesh.clone(),
                Some(_) => {
                    let color = scene.color(i.colour);
                    i.placed(
                        &model.geometry,
                        display.as_ref(),
                        i.mesh.look,
                        color,
                        |_| true,
                    )
                }
            };
            i.shade(pcb, &mesh);
            out.push(mesh);
        }
        for i in self.decals.meshes.iter().filter(shown) {
            let color = scene.color(i.colour);
            let mesh = i.placed(
                &self.decals.geometry,
                display.as_ref(),
                i.mesh.look,
                color,
                |_| true,
            );
            i.shade(pcb, &mesh);
            out.push(mesh);
        }
        out
    }

    fn current_shadow_view(&self) -> ShadowView {
        let stack = self.model.as_ref().map(|m| &m.stack);
        (
            theme::is_dark(),
            self.camera.pitch < 0.0,
            ShadowLayers::of(&self.layers, stack).following(self.fade.is_some()),
        )
    }

    /// Rebuild the shadow slot when the theme, the side seen or the shown
    /// layers changed. The model's PBR buffer is not touched.
    pub(crate) fn publish_shadows(&mut self) {
        let view = self.current_shadow_view();
        if self.shadow_view == Some(view) {
            return;
        }
        self.shadow_view = Some(view);
        let (dark, below, shown) = view;
        let peak = SHADOW_ALPHA[usize::from(dark)];
        let contact = CONTACT_ALPHA[usize::from(dark)];
        let display = self.display;
        let mut scene = GpuScene::default();
        if let Some(model) = self.model.as_ref() {
            let mut add = |vertices: &[ShadowVertex], peak: f32| {
                for (p, weight) in vertices {
                    let alpha = (peak * weight.clamp(0.0, 1.0)).round() as u8;
                    let color = scene.color([0, 0, 0, alpha]);
                    scene.trans_tri(display::point(&display, *p), [0.0; 3], color);
                }
            };
            if below {
                if shown.bottom {
                    add(&model.shadows.bottom, contact);
                }
            } else {
                if shown.ground {
                    add(&model.shadows.ground, peak);
                }
                if shown.top {
                    add(&model.shadows.top, contact);
                }
            }
        }
        Self::publish(&self.sketch_slot, &mut self.sketch_key, scene);
    }

    #[cfg(test)]
    pub fn highlight(&mut self, ids: Vec<u64>) {
        self.highlight_selected(ids, Vec::new());
    }

    /// The highlighted pick identities.
    #[cfg(test)]
    pub fn highlighted(&self) -> &[u64] {
        &self.highlighted
    }

    /// [`Self::highlight`] with `selected` (the picked object's identities,
    /// also in `ids`) drawn in a stronger tint than the rest (its net).
    #[cfg(test)]
    pub fn highlight_selected(&mut self, ids: Vec<u64>, selected: Vec<u64>) {
        self.highlight_selected_grouped(ids, selected, Vec::new());
    }

    /// [`Self::highlight_selected`] with a ring group per `selected` pick
    /// identity (e.g. one group per selected part so its body and pads merge
    /// into one selection-ring bounding box).
    pub fn highlight_selected_grouped(
        &mut self,
        ids: Vec<u64>,
        selected: Vec<u64>,
        groups: Vec<u64>,
    ) {
        if self.highlighted != ids || self.selected != selected || self.selected_groups != groups {
            self.highlighted = ids;
            self.selected = selected;
            self.selected_groups = groups;
            self.forget_rings();
            self.publish_highlight();
        }
    }

    /// The selection, the model or the shown layers changed: the rings'
    /// bounds are made again when next drawn.
    fn forget_rings(&mut self) {
        self.ring_boxes = Default::default();
    }

    /// The model-space bounds of each selected object's shown bodies, in
    /// the order the model first names them: one pass over the geometry,
    /// with the selection looked up by hash.
    /// The bounds of a shown item's bodies, in the model.
    pub fn item_bounds(&self, item: u64) -> Option<([f64; 3], [f64; 3])> {
        self.model
            .as_ref()?
            .geometry
            .iter()
            .filter(|g| g.item == Some(item) && self.layers.shows(g))
            .map(|g| (g.min, g.max))
            .reduce(|(lo, hi), (min, max)| {
                (
                    std::array::from_fn(|k| lo[k].min(min[k])),
                    std::array::from_fn(|k| hi[k].max(max[k])),
                )
            })
    }

    fn selected_boxes(&self) -> Vec<Aabb3> {
        let Some(model) = self.model.as_ref().filter(|_| !self.selected.is_empty()) else {
            return Vec::new();
        };
        let group_of: std::collections::HashMap<u64, u64> = self
            .selected
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, self.selected_groups.get(i).copied().unwrap_or(id)))
            .collect();
        let mut at: std::collections::HashMap<u64, usize> = Default::default();
        let mut boxes: Vec<Aabb3> = Vec::new();
        for g in model.geometry.iter().filter(|g| self.layers.shows(g)) {
            let Some(&group) = g.item.and_then(|i| group_of.get(&i)) else {
                continue;
            };
            let index = *at.entry(group).or_insert_with(|| {
                boxes.push(Aabb3::EMPTY);
                boxes.len() - 1
            });
            if let Some(b) = boxes.get_mut(index) {
                b.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
                b.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
            }
        }
        boxes
    }

    /// The selection: cached flat blocks of the highlighted items in the
    /// selection colour. Model geometry and its key stay as they are.
    fn publish_highlight(&mut self) {
        // When Follow-the-Net X-Ray is active, tint ALL focused net bodies
        // (PCB tracks, pads, vias, fills, AND FFC conductors) in the active
        // physically grounded metallic copper/gold/silver palette (and `fs_hl`
        // emits linear HDR radiance above `1.35` bloom threshold).
        let (rgba, strong) = if self.following() {
            self.follow_net_glow.palette_rgba()
        } else {
            let selected = crate::palette::board().selected;
            (
                [selected.r(), selected.g(), selected.b(), HIGHLIGHT_ALPHA],
                [selected.r(), selected.g(), selected.b(), SELECTED_ALPHA],
            )
        };
        // Solidcraft's pre-highlight: the face lifted, its outline in the
        // hover edge colour ([`surface`]).
        let t = theme::Tokens::get();
        // Over the lit model, the lift is white at about three times its
        // share.
        let face = [255, 255, 255, t.hover_face_lift.saturating_mul(3)];
        let edge = t.hover_edge;
        let edge = [edge.r(), edge.g(), edge.b(), 255];
        let mut scene =
            GpuScene::with_palette(Palette::with_stable(vec![rgba, strong, face, edge]));
        let tinted = &self.highlighted;
        if let Some(model) = &self.model {
            let tinted: std::collections::HashSet<u64> = tinted.iter().copied().collect();
            scene.blocks = model
                .highlight
                .iter()
                .filter(|(item, layer, _)| tinted.contains(item) && self.layers.draws(*layer))
                .map(|(_, _, block)| block.clone())
                .collect();
            if !tinted.is_empty() {
                let selected: std::collections::HashSet<u64> =
                    self.selected.iter().copied().collect();
                let display = self.display_place();
                scene.selected_instanced = model
                    .instanced
                    .iter()
                    .filter(|i| self.layers.draws(i.layer))
                    .filter_map(|i| {
                        i.highlight(&model.geometry, display.as_ref(), &tinted, &selected)
                    })
                    .collect();
            }
        }
        if let Some((_, block)) = &self.hovered {
            scene.blocks.push(block.clone());
        }
        Self::publish(&self.hl_slot, &mut self.hl_key, scene);
    }

    /// The nearest shown body under a pixel of a `width` × `height` view
    /// and the distance along the pointer ray, accelerated by the model's
    /// 2D [`sparksmith_core::layout::grid::BoundsGrid`] spatial index.
    /// In the follow-the-net look the solid net is what lies under the
    /// pointer where the ray meets it: the faded bodies in front of it are
    /// seen through, and passed through.
    fn hit(&self, x: f64, y: f64, width: f64, height: f64) -> Option<(f64, &Geometry)> {
        let model = self.model.as_ref()?;
        let (origin, direction) = self.camera.ray(x, y, width, height);
        let (origin, direction) = self.model_ray(origin, direction);
        let candidates = ray_candidates(model, origin, direction);
        let mut best: Option<(f64, &Geometry)> = None;
        let mut best_opaque: Option<(f64, &Geometry)> = None;
        let mut best_solid: Option<(f64, &Geometry)> = None;
        let fade = self.fade.as_deref();
        for idx in candidates {
            let Some(g) = model.geometry.get(idx) else {
                continue;
            };
            if !self.layers.shows(g) || !box_hit(g, origin, direction) {
                continue;
            }
            let Some((d, _)) = g.raycast(origin, direction) else {
                continue;
            };
            if let Some(fade) = fade
                && fade.keeps(g)
                && best_solid.is_none_or(|(bd, _)| d.total_cmp(&bd).is_lt())
            {
                best_solid = Some((d, g));
            }
            if idx < model.opaque_pick_count
                && best_opaque.is_none_or(|(bd, _)| d.total_cmp(&bd).is_lt())
            {
                best_opaque = Some((d, g));
            }
            if best.is_none_or(|(bd, _)| d.total_cmp(&bd).is_lt()) {
                best = Some((d, g));
            }
        }
        best_solid.or(best_opaque).or(best)
    }

    /// Reference O(N) linear scan pick for exact parity verification in tests.
    #[cfg(test)]
    fn hit_linear(&self, x: f64, y: f64, width: f64, height: f64) -> Option<(f64, &Geometry)> {
        let model = self.model.as_ref()?;
        let (origin, direction) = self.camera.ray(x, y, width, height);
        let (origin, direction) = self.model_ray(origin, direction);
        let hits = model
            .geometry
            .iter()
            .filter(|g| self.layers.shows(g))
            .filter(|g| box_hit(g, origin, direction))
            .filter_map(|g| g.raycast(origin, direction).map(|(d, _)| (d, g)));
        let nearest = |a: &(f64, &Geometry), b: &(f64, &Geometry)| a.0.total_cmp(&b.0);
        if let Some(fade) = self.fade.as_deref()
            && let Some(solid) = hits.clone().filter(|(_, g)| fade.keeps(g)).min_by(nearest)
        {
            return Some(solid);
        }
        hits.min_by(nearest)
    }

    /// The rings marking selected objects that are small on screen in a
    /// `width` × `height` view: each one's centre and radius in view
    /// points. Shown layers only; a net's other objects get none.
    fn selection_rings(&self, width: f64, height: f64) -> Vec<([f64; 2], f64)> {
        let boxes = self.ring_boxes.get_or_init(|| self.selected_boxes());
        let radius = self.bounds.diagonal();
        boxes
            .iter()
            .filter_map(|b| {
                let (lo, hi) = ([b.min.x, b.min.y, b.min.z], [b.max.x, b.max.y, b.max.z]);
                let mut screen: Option<[f64; 4]> = None;
                for k in 0..8 {
                    let corner =
                        std::array::from_fn(|i| if (k >> i) & 1 == 0 { lo[i] } else { hi[i] });
                    let [x, y, z] = self.display.apply(corner);
                    let (sx, sy, _) =
                        self.camera
                            .to_screen(Vec3::new(x, y, z), width, height, radius)?;
                    let s = screen.get_or_insert([sx, sy, sx, sy]);
                    *s = [s[0].min(sx), s[1].min(sy), s[2].max(sx), s[3].max(sy)];
                }
                let [x0, y0, x1, y1] = screen?;
                let size = (x1 - x0).max(y1 - y0);
                (size < SMALL_SELECTION_PT).then(|| {
                    let half = 0.5 * (x1 - x0).hypot(y1 - y0);
                    (
                        [(x0 + x1) / 2.0, (y0 + y1) / 2.0],
                        (half + 3.0).max(RING_RADIUS_PT),
                    )
                })
            })
            .collect()
    }

    /// Every shown body's pick identity along the pointer ray through a
    /// pixel of a `width` × `height` view, nearest first, each once: what
    /// lies under the pointer, the bodies seen through too.
    pub fn picks_along(&self, x: f64, y: f64, width: f64, height: f64) -> Vec<u64> {
        let Some(model) = self.model.as_ref() else {
            return Vec::new();
        };
        let (origin, direction) = self.camera.ray(x, y, width, height);
        let (origin, direction) = self.model_ray(origin, direction);
        let candidates = ray_candidates(model, origin, direction);
        let mut hits: Vec<(f64, u64)> = candidates
            .into_iter()
            .filter_map(|i| model.geometry.get(i))
            .filter(|g| self.layers.shows(g))
            .filter(|g| box_hit(g, origin, direction))
            .filter_map(|g| Some((g.raycast(origin, direction)?.0, g.item?)))
            .collect();
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut seen = std::collections::HashSet::new();
        hits.into_iter()
            .filter_map(|(_, item)| seen.insert(item).then_some(item))
            .collect()
    }

    /// [`Self::picks_along`] at a screen point of the view last drawn.
    pub fn picks_at(&self, at: egui::Pos2) -> Vec<u64> {
        let Some(rect) = self.rect else {
            return Vec::new();
        };
        self.picks_along(
            f64::from(at.x - rect.left()),
            f64::from(at.y - rect.top()),
            f64::from(rect.width()),
            f64::from(rect.height()),
        )
    }

    /// The pick identity under a pixel of a `width` × `height` view.
    pub fn pick(&self, x: f64, y: f64, width: f64, height: f64) -> Option<u64> {
        self.hit(x, y, width, height).and_then(|(_, g)| g.item)
    }

    /// The model point under a pixel, or where the pointer ray meets the
    /// board's mid-plane: the anchor for zooming and orbiting.
    fn surface_point(&self, x: f64, y: f64, width: f64, height: f64) -> Option<Vec3> {
        let (origin, direction) = self.camera.ray(x, y, width, height);
        if let Some((d, _)) = self.hit(x, y, width, height) {
            // A rigid display transform keeps distances along the ray.
            return Some(origin + direction * d);
        }
        let plane = self.bounds.center().z;
        let t = (plane - origin.z) / direction.z;
        (t.is_finite() && t > 0.0).then(|| origin + direction * t)
    }

    /// Supersampling once the view has held still (Solidcraft's adaptive
    /// pattern), asking for the repaint that draws it.
    fn supersampling(
        &mut self,
        ctx: &egui::Context,
        view_proj: &[[f32; 4]; 4],
        size: [f32; 2],
    ) -> f32 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        view_proj
            .iter()
            .flatten()
            .chain(&size)
            .for_each(|x| x.to_bits().hash(&mut h));
        let view = h.finish();
        let now = ctx.input(|i| i.time);
        if view != self.settle.0 {
            self.settle = (view, now);
        }
        let still = now - self.settle.1;
        if still < SETTLE {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(SETTLE - still + 0.01));
            1.0
        } else {
            SUPERSAMPLE
        }
    }

    /// Vertical backdrop gradient `(top, bottom)` for the active [`StudioBackdrop`].
    /// `DarkCad` stays dark charcoal even when the UI theme is Light so it
    /// remains visually distinct from `StudioLight`.
    pub(crate) fn backdrop_gradient(
        backdrop: StudioBackdrop,
        realistic: bool,
        dark_theme: bool,
    ) -> (egui::Color32, egui::Color32) {
        if realistic {
            match backdrop {
                StudioBackdrop::StudioLight => (
                    egui::Color32::from_rgb(0xeb, 0xed, 0xf0),
                    egui::Color32::from_rgb(0xd4, 0xd8, 0xde),
                ),
                StudioBackdrop::StudioDark => (
                    egui::Color32::from_rgb(0x25, 0x28, 0x30),
                    egui::Color32::from_rgb(0x13, 0x15, 0x1a),
                ),
                StudioBackdrop::DarkCad => (
                    egui::Color32::from_rgb(0x2c, 0x2f, 0x34),
                    egui::Color32::from_rgb(0x17, 0x19, 0x1c),
                ),
            }
        } else if dark_theme {
            (
                egui::Color32::from_rgb(0x2c, 0x2f, 0x34),
                egui::Color32::from_rgb(0x17, 0x19, 0x1c),
            )
        } else {
            (
                egui::Color32::from_rgb(0xe9, 0xeb, 0xee),
                egui::Color32::from_rgb(0xc8, 0xcc, 0xd1),
            )
        }
    }

    /// Studio sweep behind the model matching the active [`StudioBackdrop`].
    fn background(ui: &egui::Ui, rect: egui::Rect, backdrop: StudioBackdrop, realistic: bool) {
        let (top, bottom) = Self::backdrop_gradient(backdrop, realistic, theme::is_dark());
        let mut mesh = egui::Mesh::default();
        for (pos, color) in [
            (rect.left_top(), top),
            (rect.right_top(), top),
            (rect.right_bottom(), bottom),
            (rect.left_bottom(), bottom),
        ] {
            mesh.colored_vertex(pos, color);
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));
    }

    /// The frame drawn for a view of `size_px` pixels.
    pub(crate) fn frame(&self, view_proj: [[f32; 4]; 4], size_px: [f32; 2], ssaa: f32) -> Frame {
        let eye = self.camera.eye().to_f32();
        Frame {
            // While a see-through look draws (the net followed, X-ray), the
            // faded bodies are lit by Solidcraft's display drawing, which
            // takes the frame's direct lights when it has them: the studio
            // rig alone, tone mapped per channel, leaves them a dark smoke.
            // Without them they take the modelling light the Standard look
            // has, and the solid bodies keep the studio.
            product_lights: (self.realistic && self.fade.is_none())
                .then(|| lighting::studio_for(&self.camera, &self.bounds, self.backdrop)),
            moving: None,
            edge_px: solidcraft_viewport_gpu::view::EDGE_PX,
            occlusion: false,
            motions: Default::default(),
            ground: None,
            preview_bounds: None,
            product: false,
            upload_error: None,
            key: self.key,
            slot: self.slot.clone(),
            sketch_key: self.sketch_key,
            sketch_slot: self.sketch_slot.clone(),
            hl_key: self.hl_key,
            hl_slot: self.hl_slot.clone(),
            hover_body: None,
            pv_key: self.pv_key,
            pv_slot: if self.pv_key == 0 {
                self.empty.clone()
            } else {
                self.pv_slot.clone()
            },
            pv_hide: self.pv_key == 0,
            view_proj,
            // Taken from `view_proj`, as before Solidcraft could be handed it.
            turned_depth: None,
            back: self.camera.back().to_f32(),
            size_px,
            clip: [[0.0; 4]; solidcraft_viewport_gpu::view::MAX_SECTION_PLANES],
            clip_hatch: [0; solidcraft_viewport_gpu::view::MAX_SECTION_PLANES],
            selection_all: false,
            cap: [0.0; 4],
            images: vec![],
            clouds: vec![],
            analysis: [0.0; 8],
            analysis_colors: [0.0; 36],
            access: None,
            outline: false,
            eye: [
                eye[0],
                eye[1],
                eye[2],
                if self.camera.fov > 0.0 { 1.0 } else { 0.0 },
            ],
            ao_radius: lighting::ao_radius(&self.bounds),
            ao_samples: AO_SAMPLES[usize::from(ssaa <= 1.0)],
            ssaa,
            hover_tint: [0.1; 3],
            selection_tint: [0.8, 0.7, 0.1],
            hatch: Default::default(),
            sky: [0.0; 4],
        }
    }

    /// Update or clear the live 3D PDN heatmap overlay without rebuilding any
    /// board geometry or material streams; while the view is exploded it is
    /// drawn moved with its copper layer.
    pub fn set_pdn_heatmap(&mut self, overlay: Option<PdnHeatmapOverlay>) {
        self.keep_heatmap(overlay);
    }

    fn publish_pdn_heatmap(&mut self, overlay: Option<PdnHeatmapOverlay>) {
        if let Ok(mut slot) = self.pdn_heatmap_slot.lock() {
            match overlay {
                Some(ov) => {
                    *slot = Some(ov);
                    self.pdn_heatmap_key = next_key();
                }
                None => {
                    *slot = None;
                    self.pdn_heatmap_key = 0;
                }
            }
        }
    }

    /// Whether a live 3D PDN heatmap overlay is currently active on this viewport.
    pub fn pdn_heatmap_active(&self) -> bool {
        self.pdn_heatmap_key != 0
    }

    /// Publish or clear display-only 3D assembly overlays (collision AABB wireframes,
    /// translate/rotate gizmo axes, connector-pair snap guides) without rebuilding geometry.
    pub fn set_assembly_overlay(&mut self, overlay: Option<&crate::pcb_renderer::AssemblyOverlay>) {
        match overlay {
            Some(ov) if !ov.is_empty() => {
                Self::publish(
                    &self.assembly_overlay_slot,
                    &mut self.assembly_overlay_key,
                    ov.to_gpu_scene(),
                );
            }
            _ => {
                if self.assembly_overlay_key != 0 {
                    Self::publish(
                        &self.assembly_overlay_slot,
                        &mut self.assembly_overlay_key,
                        GpuScene::default(),
                    );
                    self.assembly_overlay_key = 0;
                }
            }
        }
    }

    /// Project a 3D world point (mm) into egui screen coordinates inside the last drawn viewport.
    pub fn project_world_to_screen(&self, pt_mm: [f64; 3]) -> Option<egui::Pos2> {
        let rect = self.rect?;
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return None;
        }
        let radius = self.bounds.diagonal().max(1.0);
        let (sx, sy, depth) = self.camera.to_screen(
            Vec3::new(pt_mm[0], pt_mm[1], pt_mm[2]),
            f64::from(rect.width()),
            f64::from(rect.height()),
            radius,
        )?;
        if !sx.is_finite() || !sy.is_finite() || !depth.is_finite() {
            return None;
        }
        Some(egui::pos2(rect.left() + sx as f32, rect.top() + sy as f32))
    }

    /// Realistic PCB frame drawn by Sparksmith's [`PcbRenderer`].
    pub(crate) fn pcb_frame(
        &self,
        view_proj: [[f32; 4]; 4],
        size_px: [f32; 2],
        ssaa: f32,
    ) -> PcbFrame {
        PcbFrame {
            frame: self.frame(view_proj, size_px, ssaa),
            pcb_key: self.pcb_key,
            pcb_slot: self.pcb_slot.clone(),
            pdn_heatmap_key: self.pdn_heatmap_key,
            pdn_heatmap_slot: self.pdn_heatmap_slot.clone(),
            assembly_overlay_key: self.assembly_overlay_key,
            assembly_overlay_slot: self.assembly_overlay_slot.clone(),
            product_look: lighting::look_for(self.studio_preset, Some(&self.bounds)),
            units_per_mm: 1.0,
            backdrop: self.backdrop,
            tonemap: self.tonemap,
            bounds: self.bounds,
            shadow_key_dir: lighting::shadow_key_direction(&self.camera, self.backdrop).to_f32(),
            follow_net_glow: self.following().then_some(self.follow_net_glow),
        }
    }

    /// Draw the view; `Some(pick)` when it was clicked. `caps` says what
    /// the left button and the keys may do to the camera there.
    pub fn show(&mut self, ui: &mut egui::Ui, caps: NavCaps) -> Option<Option<u64>> {
        let (rect, response) =
            ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return None;
        }
        let (w, h) = (f64::from(rect.width()), f64::from(rect.height()));
        self.aspect = w / h;
        self.rect = Some(rect);
        self.focused = response.has_focus();
        if self.fit_pending {
            self.fit_pending = false;
            self.fit_to(self.aspect);
        }
        // Received decals may start a repack (`publish_instanced`): look
        // again until it lands.
        if self.receive_repack() | self.receive_decals() | self.receive_explode()
            || self.repack.is_some()
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(16));
        }
        let local = |p: egui::Pos2| (f64::from(p.x - rect.left()), f64::from(p.y - rect.top()));
        self.cube = caps.cube;
        let cube_owns = caps.cube && self.cube_input(ui, rect);
        self.navigate(ui, rect, &response, caps);
        if self.shadow_view != Some(self.current_shadow_view()) {
            self.publish_shadows();
        }
        Self::background(ui, rect, self.backdrop, self.realistic);
        let pp = ui.ctx().pixels_per_point();
        let size_px = [rect.width() * pp, rect.height() * pp];
        let view_proj = self
            .camera
            .view_proj_bounds(
                f64::from(rect.width() / rect.height()),
                &sparksmith_solidcraft::render::view_bounds(&self.bounds),
            )
            .to_f32();
        let ssaa = self.supersampling(ui.ctx(), &view_proj, size_px);
        if self.realistic {
            let cb = PcbViewportCallback(self.pcb_frame(view_proj, size_px, ssaa));
            ui.painter()
                .add(egui_wgpu::Callback::new_paint_callback(rect, cb));
        } else {
            let cb = ViewportCallback(self.frame(view_proj, size_px, ssaa));
            ui.painter()
                .add(egui_wgpu::Callback::new_paint_callback(rect, cb));
        }
        let ring = egui::Stroke::new(RING_STROKE_PT, crate::palette::board().selected);
        for ([x, y], r) in self.selection_rings(w, h) {
            let centre = rect.min + egui::vec2(x as f32, y as f32);
            ui.painter_at(rect).circle_stroke(centre, r as f32, ring);
        }
        if caps.cube {
            self.paint_cube(ui, rect);
        }
        let painter = ui.painter_at(rect);
        let spot_consumed =
            crate::spot_tool::handle_3d_viewport(ui, &painter, rect, &view_proj, |at| {
                self.spot_pick_3d(at)
            });
        if spot_consumed {
            return None;
        }
        // A press that ended as a click selects, Space or Cmd/Ctrl held or
        // not: navigation only begins once it is a drag.
        if response.clicked()
            && !cube_owns
            && let Some(p) = response.interact_pointer_pos()
        {
            let (x, y) = local(p);
            self.clicked_at = Some(p);
            return Some(self.pick(x, y, w, h));
        }
        None
    }

    /// Resolve a screen point into a 3D Spot Tool pick (`node_key`,
    /// `local_pos_mm`, `normal_dir`) plus structured [`SpatialHits`].
    pub fn spot_pick_3d(
        &self,
        at: egui::Pos2,
    ) -> Option<(
        sparksmith_assist::chat_snapshot::ThreeDSpatialPick,
        sparksmith_core::SpatialHits,
    )> {
        let rect = self.rect?;
        let (x, y) = (f64::from(at.x - rect.left()), f64::from(at.y - rect.top()));
        let (w, h) = (f64::from(rect.width()), f64::from(rect.height()));
        let (origin, direction) = self.camera.ray(x, y, w, h);
        let (pos, node_key, active_layer) = if let Some((d, g)) = self.hit(x, y, w, h) {
            let p = origin + direction * d;
            let key = match g.item {
                Some(id) => format!("ic__{id}"),
                None => "pcb__board".to_owned(),
            };
            (p, key, g.layer)
        } else {
            let p = self.surface_point(x, y, w, h)?;
            (p, "pcb__board".to_owned(), None)
        };
        let len = direction.x.hypot(direction.y).hypot(direction.z);
        let normal_dir = if len.is_finite() && len > 1e-6 {
            [
                (-direction.x / len) as f32,
                (-direction.y / len) as f32,
                (-direction.z / len) as f32,
            ]
        } else {
            [0.0, 0.0, 1.0]
        };
        let pos_nm = sparksmith_core::units::PointNm::from_mm_f64_rounded([pos.x, pos.y])
            .unwrap_or(sparksmith_core::units::PointNm::ORIGIN);
        let mut hits = sparksmith_core::SpatialHits::empty(
            sparksmith_core::SpatialView::ThreeD,
            sparksmith_core::SpatialQuery::Point(pos_nm),
        );
        hits.active_layer = active_layer;
        let pick = sparksmith_assist::chat_snapshot::ThreeDSpatialPick {
            node_key,
            local_pos_mm: [pos.x, pos.y, pos.z],
            normal_dir,
        };
        Some((pick, hits))
    }

    /// Where the click [`Self::show`] last reported landed.
    pub fn clicked_at(&self) -> Option<egui::Pos2> {
        self.clicked_at
    }
}

/// Resolve persisted `UserSettings::viewport_3d` slugs into live 3D studio
/// display choices, falling back cleanly to defaults for unknown slugs.
pub(crate) fn resolve_viewport_3d_settings(
    settings: &sparksmith_io::settings::Viewport3dSettings,
) -> (StudioBackdrop, StudioPreset) {
    let backdrop = StudioBackdrop::from_slug(&settings.backdrop).unwrap_or_default();
    let studio_preset = StudioPreset::from_slug(&settings.studio_preset)
        .unwrap_or_else(|| backdrop.default_studio());
    (backdrop, studio_preset)
}

/// What a camera drag does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavMode {
    Pan,
    Orbit,
}

/// What the left button and the keys may do to a 3D view's camera. The
/// trackpad, the wheel, the middle and right buttons always navigate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavCaps {
    /// Space+drag pans and Cmd/Ctrl+drag on empty space orbits. Off where
    /// the left button drags something of its own (the placement triad).
    pub primary: bool,
    /// The arrows turn the view and Cmd/Ctrl+arrows pan it. Off where the
    /// arrows nudge something.
    pub keys: bool,
    /// The navigation cube shows in the top-right corner ([`nav_cube`]).
    pub cube: bool,
}

impl NavCaps {
    /// PCB 3D: everything navigates.
    pub const BOARD: NavCaps = NavCaps {
        primary: true,
        keys: true,
        cube: true,
    };
    /// Component 3D: the left button and the arrows place the model.
    pub const PLACEMENT: NavCaps = NavCaps {
        primary: false,
        keys: false,
        cube: false,
    };
}

/// How far a tap of an arrow turns the view (degrees; Shift: a quarter turn).
const KEY_TURN_DEGREES: f64 = 15.0;
/// How far Cmd/Ctrl+arrow pans, as a share of the view's height.
const KEY_PAN_SHARE: f32 = 0.1;

impl Viewport {
    /// The model point under a screen position of the view at `rect`.
    fn surface_at(&self, rect: egui::Rect, p: egui::Pos2) -> Option<Vec3> {
        self.surface_point(
            f64::from(p.x - rect.left()),
            f64::from(p.y - rect.top()),
            f64::from(rect.width()),
            f64::from(rect.height()),
        )
    }

    /// Orbit by a pointer or finger motion about the surface point under
    /// `at`, chosen when the orbit begins.
    fn orbit_by(&mut self, rect: egui::Rect, d: egui::Vec2, at: Option<egui::Pos2>) {
        let pivot = match self.pivot {
            Some(pivot) => pivot,
            None => {
                let pivot = at.and_then(|p| self.surface_at(rect, p));
                self.pivot = Some(pivot);
                pivot
            }
        };
        let (dx, dy) = (f64::from(d.x), f64::from(d.y));
        match pivot {
            Some(pivot) => self.camera.orbit_about(dx, dy, pivot),
            None => self.camera.orbit(dx, dy),
        }
    }

    /// One frame of camera input over the view at `rect` (Solidcraft's
    /// `navigation::handle` with its default bindings).
    fn navigate(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        response: &egui::Response,
        caps: NavCaps,
    ) {
        let h = f64::from(rect.height());
        let wheel = self.trackpad.read(ui, true);
        let (hover, mods, middle, secondary_down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.modifiers,
                i.pointer.middle_down(),
                i.pointer.secondary_down(),
            )
        });
        let (primary_down, primary_pressed, primary_released) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
            )
        });
        let (delta, press, latest, could_click) = ui.input(|i| {
            (
                i.pointer.delta(),
                i.pointer.press_origin(),
                i.pointer.latest_pos(),
                i.pointer.could_any_button_be_click(),
            )
        });
        let inside = ui.is_enabled()
            && response.contains_pointer()
            && hover.is_some_and(|p| rect.contains(p));
        let on_cube = |p: egui::Pos2| caps.cube && nav_cube::owns(rect, p);
        let pressed_here = press.is_some_and(|p| rect.contains(p));
        let primary_here = press.is_some_and(|p| rect.contains(p) && !on_cube(p));
        self.middle_double_click(ui, inside);
        let mut orbiting = false;
        // Pinch and the wheel zoom toward the point under the pointer; two
        // fingers pan, and with Shift they orbit.
        if inside && wheel.moves() {
            let anchor = hover.and_then(|p| self.surface_at(rect, p));
            if wheel.pinch != 1.0 {
                self.camera.zoom_at(1.0 / f64::from(wheel.pinch), anchor);
            }
            if wheel.zoom != 0.0 {
                let per_point = f64::from(crate::navigation::ZOOM_PER_POINT);
                self.camera
                    .zoom_at((-f64::from(wheel.zoom) * per_point).exp(), anchor);
            }
            if wheel.pan != egui::Vec2::ZERO {
                self.camera
                    .pan(f64::from(wheel.pan.x), f64::from(wheel.pan.y), h);
            }
            if wheel.orbit != egui::Vec2::ZERO {
                self.orbit_by(rect, wheel.orbit, hover);
                orbiting = true;
            }
        }
        // A left press with Space held pans, and with Cmd/Ctrl on empty
        // space orbits, until the button is let go. Either starts only once
        // the press can no longer be a click, so a click selects and never
        // moves the camera.
        let typing = ui.ctx().egui_wants_keyboard_input();
        let (space_pressed, space_down) = ui.input(|i| {
            let pressed = i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Space,
                        pressed: true,
                        ..
                    }
                )
            });
            (pressed, i.key_down(egui::Key::Space))
        });
        self.space_held = space_down && (self.space_held || (space_pressed && !typing));
        let space = caps.primary && !typing && self.space_held;
        if primary_pressed && inside && primary_here {
            let command = (mods.command || mods.ctrl) && !mods.shift && !mods.alt;
            let empty = |viewport: &Self| {
                press.is_some_and(|p| {
                    let (x, y) = (f64::from(p.x - rect.left()), f64::from(p.y - rect.top()));
                    viewport.pick(x, y, f64::from(rect.width()), h).is_none()
                })
            };
            self.primary_nav = if space {
                Some(NavMode::Pan)
            } else if caps.primary && command && empty(self) {
                Some(NavMode::Orbit)
            } else {
                None
            };
        } else if !primary_down && !primary_released {
            self.primary_nav = None;
        }
        if space && (inside || primary_down) {
            ui.ctx().set_cursor_icon(if primary_down {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Grab
            });
        }
        // The right button also clicks, so it orbits only once the press can
        // no longer be one; that frame catches up with the whole way from
        // the press.
        // The left button's Space pan and Cmd/Ctrl orbit wait the same way.
        let right_drag = secondary_down && pressed_here && !could_click;
        let primary_mode = if space {
            Some(NavMode::Pan)
        } else {
            self.primary_nav
        };
        let primary_drag = primary_down && primary_here && !could_click && primary_mode.is_some();
        let delta = match (press, latest) {
            (Some(from), Some(to)) if right_drag && !self.right_drag && !middle => to - from,
            (Some(from), Some(to))
                if primary_drag && !self.primary_drag && !middle && !right_drag =>
            {
                to - from
            }
            _ => delta,
        };
        self.right_drag = right_drag;
        self.primary_drag = primary_drag;
        let mode = if middle && pressed_here {
            let shift = mods.shift && !mods.command && !mods.ctrl && !mods.alt;
            Some(if shift { NavMode::Orbit } else { NavMode::Pan })
        } else if right_drag {
            Some(NavMode::Orbit)
        } else if primary_drag {
            primary_mode
        } else {
            None
        };
        if delta.is_finite() && delta != egui::Vec2::ZERO {
            match mode {
                Some(NavMode::Pan) => self.camera.pan(f64::from(delta.x), f64::from(delta.y), h),
                Some(NavMode::Orbit) => self.orbit_by(rect, delta, press),
                None => {}
            }
        }
        orbiting |= mode == Some(NavMode::Orbit);
        if !orbiting && !self.trackpad.in_gesture() {
            self.pivot = None;
        }
        if caps.keys && inside {
            self.view_keys(ui, rect);
        }
        if !self.camera.is_valid() {
            self.camera = Camera {
                fov: FIELD_OF_VIEW,
                ..Camera::default()
            };
            self.fit();
        }
    }

    /// A middle-button double-click fits the view. Only clicks count: a
    /// press that moved (a pan) is not one, and both clicks must be the
    /// middle button's.
    fn middle_double_click(&mut self, ui: &egui::Ui, inside: bool) {
        use egui::PointerButton::{Extra1, Extra2, Middle, Primary, Secondary};
        let (double, releases, middle, other, dragging) = ui.input(|i| {
            (
                i.pointer.button_double_clicked(Middle),
                i.events
                    .iter()
                    .filter(|e| {
                        matches!(
                            e,
                            egui::Event::PointerButton {
                                button: Middle,
                                pressed: false,
                                ..
                            }
                        )
                    })
                    .count(),
                i.pointer.button_clicked(Middle),
                [Primary, Secondary, Extra1, Extra2]
                    .into_iter()
                    .any(|b| i.pointer.button_clicked(b)),
                i.pointer.is_decidedly_dragging(),
            )
        });
        let go = double && inside && !other && (self.middle_clicked || releases >= 2);
        self.middle_clicked = !(other || dragging || go) && (middle || self.middle_clicked);
        if go {
            self.fit();
        }
    }

    /// The view keys while the pointer is over the view and nothing else
    /// has the keyboard: an arrow turns the view 15° (Shift: a quarter
    /// turn), Cmd/Ctrl+arrow pans it a tenth of its height.
    fn view_keys(&mut self, ui: &egui::Ui, rect: egui::Rect) {
        let ctx = ui.ctx();
        if ctx.egui_wants_keyboard_input()
            || ctx.memory(|m| m.focused().is_some())
            || ctx.any_popup_open()
        {
            return;
        }
        let keys: Vec<(egui::Key, egui::Modifiers)> = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => Some((*key, *modifiers)),
                    _ => None,
                })
                .collect()
        });
        for (key, mods) in keys {
            if mods.alt {
                continue;
            }
            let (dx, dy) = match key {
                egui::Key::ArrowLeft => (-1.0, 0.0),
                egui::Key::ArrowRight => (1.0, 0.0),
                egui::Key::ArrowUp => (0.0, -1.0),
                egui::Key::ArrowDown => (0.0, 1.0),
                _ => continue,
            };
            if mods.command || mods.ctrl {
                // The model moves with the arrow, as under a pan drag.
                let step = rect.height() * KEY_PAN_SHARE;
                self.camera.pan(
                    f64::from(dx * step),
                    f64::from(dy * step),
                    f64::from(rect.height()),
                );
            } else {
                let degrees = if mods.shift { 90.0 } else { KEY_TURN_DEGREES };
                let (sin, cos) = f64::to_radians(degrees).sin_cos();
                let (right, up, back) = self.camera.basis();
                let toward = right * f64::from(dx) - up * f64::from(dy);
                self.camera = self.camera.looking_from(back * cos + toward * sin);
            }
        }
    }
}

/// Standard views and the navigation cube.
impl Viewport {
    /// Look at the model from a standard view, keeping the target and
    /// distance; the isometric (home) view also fits.
    pub fn standard_view(&mut self, view: sparksmith_solidcraft::viewport::StandardView) {
        self.camera.set_view(view);
        if view == sparksmith_solidcraft::viewport::StandardView::Iso {
            self.fit();
        }
    }

    /// Look at the model from `direction` (toward the eye). Straight down
    /// or up is the Top or Bottom view, turned as Layout shows the board
    /// (the board's x to the right): at the pole the heading is otherwise
    /// kept from the view before, so the cube's TOP face from the
    /// isometric view showed the board a quarter turn round (run 4, A18).
    pub fn view_from(&mut self, direction: Vec3) {
        use sparksmith_solidcraft::viewport::StandardView;
        if !(direction.is_finite() && direction.dot(direction) > 0.0) {
            return;
        }
        let Some(d) = direction.normalized() else {
            return;
        };
        let up = self.camera.up_dir();
        let along = d.dot(up);
        if along > 1.0 - 1e-9 {
            self.camera.set_view(StandardView::Top);
        } else if along < -1.0 + 1e-9 {
            self.camera.set_view(StandardView::Bottom);
        } else {
            self.camera = self.camera.looking_from(direction);
        }
    }

    /// Frame the bodies with pick identities `items` (the selection), so
    /// orbiting turns about them; `false` when none of them is drawn.
    pub fn fit_items(&mut self, items: &[u64]) -> bool {
        let Some(model) = &self.model else {
            return false;
        };
        let mut bounds = Aabb3::EMPTY;
        for g in model
            .geometry
            .iter()
            .filter(|g| g.item.is_some_and(|i| items.contains(&i)))
        {
            bounds.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
            bounds.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        }
        if bounds.is_empty() {
            return false;
        }
        let whole = self.bounds;
        self.bounds = bounds;
        self.fit_to(self.aspect);
        self.bounds = whole;
        self.fit_pending = false;
        true
    }

    /// One frame of the left button on the navigation cube: a click looks
    /// along the face or corner under it (or goes home), a drag orbits.
    /// Whether the button's press belongs to the cube this frame.
    fn cube_input(&mut self, ui: &egui::Ui, rect: egui::Rect) -> bool {
        let (pressed, down, released, press, delta, could_click) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.pointer.press_origin().or(i.pointer.interact_pos()),
                i.pointer.delta(),
                i.pointer.could_any_button_be_click(),
            )
        });
        if pressed
            && ui.is_enabled()
            && let Some(at) = press.filter(|p| nav_cube::owns(rect, *p))
        {
            self.cube_press = Some((at, false));
        }
        let Some((at, dragged)) = self.cube_press else {
            return false;
        };
        if down && !could_click && delta.is_finite() && delta != egui::Vec2::ZERO {
            self.camera.orbit(f64::from(delta.x), f64::from(delta.y));
            self.cube_press = Some((at, true));
        }
        if released || !down {
            if !dragged
                && released
                && let Some(target) = nav_cube::target(&self.camera, rect, at)
            {
                match target {
                    nav_cube::Target::Home => {
                        self.standard_view(sparksmith_solidcraft::viewport::StandardView::Iso)
                    }
                    nav_cube::Target::View(direction) => self.view_from(direction),
                }
            }
            self.cube_press = None;
        }
        true
    }

    /// Draw the navigation cube over the view at `rect`, with the hovered
    /// target's tooltip.
    fn paint_cube(&self, ui: &egui::Ui, rect: egui::Rect) {
        let hover = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| ui.is_enabled() && rect.contains(*p));
        let over = hover.filter(|p| nav_cube::owns(rect, *p));
        let dragging = self.cube_press.is_some_and(|(_, dragged)| dragged);
        nav_cube::paint(
            &ui.painter_at(rect),
            &self.camera,
            rect,
            over.filter(|_| !dragging),
            over.is_some() || self.cube_press.is_some(),
        );
        if let Some(target) = over
            .filter(|_| !dragging)
            .and_then(|p| nav_cube::target(&self.camera, rect, p))
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            let (cube, _) = nav_cube::layout(rect);
            ui.interact(
                cube,
                ui.scope_id().with("pcb-3d-cube"),
                egui::Sense::hover(),
            )
            .on_hover_text_at_pointer(nav_cube::tooltip(target));
        }
    }
}

/// Ray parameter interval `[t_enter, t_leave]` (`>= 0`) where the ray passes
/// through the 3D AABB `[min, max]`, with a small safety pad so boundary hits
/// never fall through.
fn ray_aabb_interval(
    min: [f64; 3],
    max: [f64; 3],
    origin: Vec3,
    direction: Vec3,
) -> Option<(f64, f64)> {
    const PAD: f64 = 1e-5;
    let (o, d) = (
        [origin.x, origin.y, origin.z],
        [direction.x, direction.y, direction.z],
    );
    let (mut enter, mut leave) = (0.0_f64, f64::INFINITY);
    for k in 0..3 {
        if d[k].abs() < 1e-15 {
            if o[k] < min[k] - PAD || o[k] > max[k] + PAD {
                return None;
            }
            continue;
        }
        let a = (min[k] - PAD - o[k]) / d[k];
        let b = (max[k] + PAD - o[k]) / d[k];
        enter = enter.max(a.min(b));
        leave = leave.min(a.max(b));
    }
    if !(enter.is_finite() && leave.is_finite()) || enter > leave + 1e-6 {
        return None;
    }
    Some((enter.max(0.0), leave.max(0.0)))
}

/// Candidate `model.geometry` indices along `(origin, direction)` in ascending
/// index order, queried from `model.pick_grid`. Guarantees a superset of every
/// body whose 3D AABB the ray hits, preserving exact linear-scan tie-breaking.
fn ray_candidates(model: &ModelScene, origin: Vec3, direction: Vec3) -> Vec<usize> {
    use sparksmith_core::geometry::Bounds;
    const PICK_REACH_MM: f64 = 1e-3;
    const STEP_MM: f64 = 12.0;
    const MAX_STEPS: usize = 64;

    if model.bounds.is_empty() || model.geometry.is_empty() {
        return Vec::new();
    }
    let min = [model.bounds.min.x, model.bounds.min.y, model.bounds.min.z];
    let max = [model.bounds.max.x, model.bounds.max.y, model.bounds.max.z];
    let Some((t0, t1)) = ray_aabb_interval(min, max, origin, direction) else {
        return Vec::new();
    };
    let at_xy = |t: f64| [origin.x + direction.x * t, origin.y + direction.y * t];
    let p0 = at_xy(t0);
    let p1 = at_xy(t1);
    let dx = (p1[0] - p0[0]).abs();
    let dy = (p1[1] - p0[1]).abs();
    let seg_len = dx.hypot(dy);
    let mut out = Vec::new();
    if dx.min(dy) <= 8.0 || seg_len <= 16.0 {
        let query = Bounds::point(p0).including(p1);
        model.pick_grid.near(&query, PICK_REACH_MM, &mut out);
        return out;
    }
    // Shallow diagonal ray: march along the 2D segment in tight boxes so we
    // never query the empty off-diagonal corners of the segment's AABB.
    let steps = (seg_len / STEP_MM).ceil().clamp(2.0, MAX_STEPS as f64) as usize;
    let mut chunk = Vec::new();
    for s in 0..steps {
        let ta = t0 + (t1 - t0) * (s as f64 / steps as f64);
        let tb = t0 + (t1 - t0) * ((s + 1) as f64 / steps as f64);
        let query = Bounds::point(at_xy(ta)).including(at_xy(tb));
        model.pick_grid.near(&query, PICK_REACH_MM, &mut chunk);
        out.extend_from_slice(&chunk);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether the ray meets a body's bounding box ahead of its origin: a cheap
/// test before the triangles.
fn box_hit(g: &Geometry, origin: Vec3, direction: Vec3) -> bool {
    let (o, d) = (
        [origin.x, origin.y, origin.z],
        [direction.x, direction.y, direction.z],
    );
    let (mut enter, mut leave) = (0.0_f64, f64::INFINITY);
    for k in 0..3 {
        if d[k].abs() < 1e-15 {
            if o[k] < g.min[k] || o[k] > g.max[k] {
                return false;
            }
            continue;
        }
        let a = (g.min[k] - o[k]) / d[k];
        let b = (g.max[k] - o[k]) / d[k];
        enter = enter.max(a.min(b));
        leave = leave.min(a.max(b));
    }
    enter <= leave + 1e-9
}

mod decals;
mod display;
mod explode;
pub use explode::EXPLODE_GAP_MM;
mod follow;
pub mod nav_cube;
pub mod pictures;
pub mod surface;
pub use decals::DecalRequest;
#[allow(unused_imports)]
pub use pictures::{SnapshotCameraPreset, SnapshotViewMode, capture_snapshot_png};

#[cfg(test)]
mod navigation_tests;
#[cfg(test)]
mod selection_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::{CopperLayer, Layer};
    use sparksmith_solidcraft::material::BodyKind;

    pub(super) fn demo() -> Result<Viewport, Box<dyn std::error::Error>> {
        let project = crate::model_scene::tests::demo_project()?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let mut viewport = Viewport::detached();
        viewport.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
        viewport.fit();
        Ok(viewport)
    }

    pub(super) fn vias(count: usize) -> Result<Viewport, Box<dyn std::error::Error>> {
        let project = crate::model_scene::tests::via_project(count)?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let mut viewport = Viewport::detached();
        viewport.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
        viewport.fit();
        Ok(viewport)
    }

    /// The published instanced meshes: key, triangles' address and
    /// placements.
    fn instanced(slot: &SceneSlot) -> Vec<(u64, usize, usize)> {
        slot.lock()
            .ok()
            .and_then(|s| {
                s.as_ref().map(|s| {
                    s.instanced
                        .iter()
                        .map(|m| (m.key, Arc::as_ptr(&m.tris) as usize, m.count()))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// The via bodies' plan centre and top, seen from straight above.
    pub(super) fn above_via(
        viewport: &mut Viewport,
        index: usize,
    ) -> Result<(u64, f64, f64), Box<dyn std::error::Error>> {
        let (w, h) = (800.0, 600.0);
        let model = viewport.model.as_ref().ok_or("no model")?;
        let mut items: Vec<u64> = model
            .geometry
            .iter()
            .filter(|g| g.kind == BodyKind::ViaCopper)
            .filter_map(|g| g.item)
            .collect();
        items.dedup();
        let item = *items.get(index).ok_or("no such via")?;
        let mut b = Aabb3::EMPTY;
        for g in model.geometry.iter().filter(|g| g.item == Some(item)) {
            b.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
            b.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        }
        // On the ring, beside the drill.
        let at = Vec3::new(b.center().x + 0.22, b.center().y, b.max.z);
        viewport.camera.target = at;
        viewport.camera.yaw = 0.0;
        viewport.camera.pitch = 1.55;
        viewport.camera.distance = 6.0;
        let (x, y, _) = viewport
            .camera
            .to_screen(at, w, h, viewport.bounds.diagonal())
            .ok_or("behind the eye")?;
        Ok((item, x, y))
    }

    /// A click over a via picks that via, though its bodies are placements
    /// of meshes every via shares; with the vias' layer hidden it passes
    /// through to what lies below.
    #[test]
    fn a_click_picks_the_via_instance_under_the_pointer() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let (w, h) = (800.0, 600.0);
        for index in [0, 17, 39] {
            let (item, x, y) = above_via(&mut viewport, index)?;
            let hit = viewport.hit(x, y, w, h).ok_or("nothing hit")?;
            assert!(hit.1.place.is_some(), "{:?} is drawn instanced", hit.1.kind);
            assert_eq!(viewport.pick(x, y, w, h), Some(item), "via {index}");
        }
        let (item, x, y) = above_via(&mut viewport, 17)?;
        viewport.set_layer(ViewLayer::Vias, false);
        viewport.set_layer(ViewLayer::Mask(Layer::Top), false);
        settle(&mut viewport)?;
        assert_ne!(viewport.pick(x, y, w, h), Some(item));
        Ok(())
    }

    /// Hiding the vias' layer leaves their instanced meshes out of the
    /// published scene; showing it again publishes the same shared
    /// triangles (their GPU buffers are kept), with every placement, and
    /// no mesh is rebuilt.
    #[test]
    fn a_layer_toggle_hides_instanced_vias_without_a_rebuild()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let model = viewport.model.as_ref().ok_or("no model")?;
        let meshes: Vec<usize> = model
            .geometry
            .iter()
            .map(|g| Arc::as_ptr(&g.mesh) as usize)
            .collect();
        let of_vias: Vec<u64> = model
            .instanced
            .iter()
            .filter(|i| i.layer == ViewLayer::Vias)
            .map(|i| i.mesh.key)
            .collect();
        assert!(!of_vias.is_empty());
        let shown = instanced(&viewport.slot);
        let generation = viewport.generation;
        viewport.set_layer(ViewLayer::Vias, false);
        settle(&mut viewport)?;
        let hidden = instanced(&viewport.slot);
        assert!(hidden.iter().all(|(key, _, _)| !of_vias.contains(key)));
        assert_eq!(
            hidden,
            shown
                .iter()
                .filter(|(key, _, _)| !of_vias.contains(key))
                .copied()
                .collect::<Vec<_>>()
        );
        viewport.set_layer(ViewLayer::Vias, true);
        settle(&mut viewport)?;
        assert_eq!(instanced(&viewport.slot), shown);
        assert_eq!(viewport.generation, generation, "the model was not rebuilt");
        let after: Vec<usize> = viewport
            .model
            .as_ref()
            .map(|m| {
                m.geometry
                    .iter()
                    .map(|g| Arc::as_ptr(&g.mesh) as usize)
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(after, meshes);
        Ok(())
    }

    /// VM check #7: a selected via, a few points across in the fitted
    /// board, gets a ring around it in the selection colour; zoomed in
    /// until it is large, the tint alone shows it. Its net's other vias
    /// (highlighted, not selected) get none.
    #[test]
    fn a_small_selected_via_gets_a_ring() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let (w, h) = (800.0, 600.0);
        let (item, _, _) = above_via(&mut viewport, 5)?;
        let (other, _, _) = above_via(&mut viewport, 6)?;
        viewport.fit();
        viewport.highlight_selected(vec![item, other], vec![item]);
        let rings = viewport.selection_rings(w, h);
        let [([cx, cy], r)] = rings[..] else {
            return Err(format!("one ring, got {rings:?}").into());
        };
        assert!(r >= RING_RADIUS_PT, "{r}");
        let model = viewport.model.as_ref().ok_or("no model")?;
        let mut b = Aabb3::EMPTY;
        for g in model.geometry.iter().filter(|g| g.item == Some(item)) {
            b.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
            b.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        }
        let (vx, vy, _) = viewport
            .camera
            .to_screen(b.center(), w, h, viewport.bounds.diagonal())
            .ok_or("behind the eye")?;
        assert!((cx - vx).hypot(cy - vy) < r, "round the via");
        // Close up (as `above_via` frames it) the via is large: no ring.
        above_via(&mut viewport, 5)?;
        viewport.camera.distance = 1.0;
        assert!(viewport.selection_rings(w, h).is_empty());
        viewport.highlight_selected(vec![], vec![]);
        viewport.fit();
        assert!(viewport.selection_rings(w, h).is_empty());
        Ok(())
    }

    /// Selecting a via draws exactly its copper placements again in the
    /// selection colour, from the shared triangles (its display-only bore
    /// shadow and tent dome, which would cover the open drill, are left
    /// out); a hidden layer's are left out.
    #[test]
    fn a_selected_via_highlights_its_own_placements() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let (item, _, _) = above_via(&mut viewport, 5)?;
        let model = viewport.model.as_ref().ok_or("no model")?;
        let bodies = model
            .geometry
            .iter()
            .filter(|g| g.item == Some(item) && g.place.is_some())
            .filter(|g| !matches!(g.kind, BodyKind::ViaBore | BodyKind::MaskCap))
            .count();
        assert!(bodies > 0);
        let model_tris: Vec<usize> = model
            .instanced
            .iter()
            .map(|i| Arc::as_ptr(&i.mesh.tris) as usize)
            .collect();
        let key = viewport.key;
        viewport.highlight(vec![item]);
        let selected = |v: &Viewport| -> Vec<(usize, usize)> {
            v.hl_slot
                .lock()
                .ok()
                .and_then(|s| {
                    s.as_ref().map(|s| {
                        s.selected_instanced
                            .iter()
                            .map(|m| (Arc::as_ptr(&m.tris) as usize, m.count()))
                            .collect()
                    })
                })
                .unwrap_or_default()
        };
        let drawn = selected(&viewport);
        assert_eq!(drawn.iter().map(|(_, n)| n).sum::<usize>(), bodies);
        assert!(drawn.iter().all(|(t, _)| model_tris.contains(t)));
        assert_eq!(viewport.key, key, "the model is not published again");
        viewport.set_layer(ViewLayer::Vias, false);
        assert!(
            selected(&viewport).iter().map(|(_, n)| n).sum::<usize>() < bodies,
            "the hidden barrel is not highlighted"
        );
        Ok(())
    }

    /// The picked via is drawn in the strong selection tint (palette
    /// entry 1) and the other vias of its net in the lighter net tint
    /// (entry 0), so one via stands out among many on the same net.
    #[test]
    fn the_picked_via_stands_out_from_its_net() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let (item, _, _) = above_via(&mut viewport, 5)?;
        let model = viewport.model.as_ref().ok_or("no model")?;
        let copper = |g: &&Geometry| {
            g.place.is_some() && !matches!(g.kind, BodyKind::ViaBore | BodyKind::MaskCap)
        };
        let net: Vec<u64> = model
            .geometry
            .iter()
            .filter(copper)
            .filter(|g| g.kind == BodyKind::ViaCopper)
            .filter_map(|g| g.item)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert!(net.len() > 1 && net.contains(&item));
        let own = model
            .geometry
            .iter()
            .filter(copper)
            .filter(|g| g.item == Some(item))
            .count();
        let all = model
            .geometry
            .iter()
            .filter(copper)
            .filter(|g| g.item.is_some_and(|i| net.contains(&i)))
            .count();
        viewport.highlight_selected(net, vec![item]);
        let colours: Vec<u32> = viewport
            .hl_slot
            .lock()
            .ok()
            .and_then(|s| {
                s.as_ref().map(|s| {
                    s.selected_instanced
                        .iter()
                        .flat_map(|m| {
                            m.instances
                                .chunks_exact(solidcraft_viewport_gpu::view::INSTANCE_SIZE)
                                .filter_map(|c| c.get(48..52)?.try_into().ok())
                                .map(u32::from_le_bytes)
                                .collect::<Vec<_>>()
                        })
                        .collect()
                })
            })
            .unwrap_or_default();
        assert_eq!(colours.iter().filter(|c| **c == 1).count(), own);
        assert_eq!(colours.iter().filter(|c| **c == 0).count(), all - own);
        Ok(())
    }

    fn blocks(slot: &SceneSlot) -> Vec<(u64, usize)> {
        slot.lock()
            .ok()
            .and_then(|s| {
                s.as_ref().map(|s| {
                    s.blocks
                        .iter()
                        .map(|b| (b.key, Arc::as_ptr(&b.bytes) as usize))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// Wait for a layer repack to land.
    pub(super) fn settle(viewport: &mut Viewport) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while viewport.receive_repack() {
            if std::time::Instant::now() > deadline {
                return Err("the repack did not finish".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    fn pbr_bytes(slot: &SceneSlot) -> Vec<u8> {
        slot.lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.tris.clone()))
            .unwrap_or_default()
    }

    fn pbr_len(slot: &SceneSlot) -> usize {
        slot.lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.tris.len()))
            .unwrap_or(0)
    }

    #[test]
    fn highlighting_recolours_cached_blocks_without_touching_the_model()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let item = viewport
            .model
            .as_ref()
            .and_then(|m| m.geometry.iter().find_map(|g| g.item))
            .ok_or("no pickable body")?;
        let (key, sketch) = (viewport.key, viewport.sketch_key);
        viewport.highlight(vec![item]);
        let first = (viewport.hl_key, blocks(&viewport.hl_slot));
        viewport.highlight(vec![]);
        viewport.highlight(vec![item]);
        let second = (viewport.hl_key, blocks(&viewport.hl_slot));
        assert_eq!((viewport.key, viewport.sketch_key), (key, sketch));
        assert_ne!(first.0, second.0);
        assert!(!first.1.is_empty());
        assert_eq!(first.1, second.1, "the same blocks and bytes are reused");
        Ok(())
    }

    #[test]
    fn hiding_the_substrate_republishes_the_model_but_no_new_blocks()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let all: Vec<u64> = viewport
            .model
            .as_ref()
            .map(|m| m.highlight.iter().map(|(i, _, _)| *i).collect())
            .unwrap_or_default();
        viewport.highlight(all);
        let before = (
            viewport.key,
            blocks(&viewport.hl_slot),
            pbr_len(&viewport.slot),
        );
        viewport.set_layers(LayerView::substrate_hidden(
            true,
            &viewport.model.as_ref().ok_or("no model")?.stack,
        ));
        settle(&mut viewport)?;
        let after = (
            viewport.key,
            blocks(&viewport.hl_slot),
            pbr_len(&viewport.slot),
        );
        assert_ne!(before.0, after.0);
        assert!(after.2 < before.2);
        assert!(after.1.iter().all(|b| before.1.contains(b)));
        assert!(
            after.1.len() < before.1.len(),
            "mask caps are hidden with the board"
        );
        Ok(())
    }

    #[test]
    fn a_theme_flip_rebuilds_only_the_shadows() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let dark = theme::is_dark();
        let before = (viewport.key, viewport.hl_key, viewport.sketch_key);
        viewport.shadow_view = Some((
            !dark,
            false,
            ShadowLayers::of(&LayerView::default(), Some(&crate::test_stack()?)),
        ));
        viewport.publish_shadows();
        let after = (viewport.key, viewport.hl_key, viewport.sketch_key);
        assert_eq!((before.0, before.1), (after.0, after.1));
        assert_ne!(before.2, after.2);
        let unchanged = viewport.sketch_key;
        viewport.publish_shadows();
        assert_eq!(viewport.sketch_key, unchanged, "nothing changed: no upload");
        Ok(())
    }

    /// The middle of the demo track, seen from straight above.
    fn above_track(viewport: &mut Viewport) -> Result<(f64, f64), Box<dyn std::error::Error>> {
        let (w, h) = (800.0, 600.0);
        let track = viewport
            .model
            .as_ref()
            .and_then(|m| m.geometry.iter().find(|g| g.kind == BodyKind::CopperTrack))
            .ok_or("no track")?;
        let middle = Vec3::new(
            (track.min[0] + track.max[0]) / 2.0,
            (track.min[1] + track.max[1]) / 2.0,
            track.max[2],
        );
        viewport.camera.target = middle;
        viewport.camera.yaw = 0.0;
        viewport.camera.pitch = 1.55;
        viewport.camera.distance = 20.0;
        let (x, y, _) = viewport
            .camera
            .to_screen(middle, w, h, viewport.bounds.diagonal())
            .ok_or("behind the eye")?;
        Ok((x, y))
    }

    /// Hiding the top mask shows the copper under it: the mask is neither
    /// drawn nor picked, the track under it is, and no mesh is rebuilt.
    #[test]
    fn hiding_the_top_mask_reveals_and_picks_the_copper_under_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let meshes: Vec<usize> = viewport
            .model
            .as_ref()
            .map(|m| {
                m.geometry
                    .iter()
                    .map(|g| Arc::as_ptr(&g.mesh) as usize)
                    .collect()
            })
            .unwrap_or_default();
        let (x, y) = above_track(&mut viewport)?;
        let (w, h) = (800.0, 600.0);
        let kind = |v: &Viewport| v.hit(x, y, w, h).map(|(_, g)| g.kind);
        assert_eq!(
            kind(&viewport),
            Some(BodyKind::MaskCap),
            "the mask covers it"
        );
        let full = pbr_len(&viewport.slot);
        viewport.set_layer(ViewLayer::Mask(Layer::Top), false);
        assert_eq!(kind(&viewport), Some(BodyKind::CopperTrack));
        settle(&mut viewport)?;
        let model = viewport.model.as_ref().ok_or("no model")?;
        let (expected, _, _) =
            model_scene::pack(&model.geometry, &[], viewport.layers(), &model.stack)?;
        assert_eq!(pbr_bytes(&viewport.slot), expected.tris);
        assert!(expected.tris.len() < full);
        let after: Vec<usize> = model
            .geometry
            .iter()
            .map(|g| Arc::as_ptr(&g.mesh) as usize)
            .collect();
        assert_eq!(meshes, after, "the cached meshes are kept");
        // Copper hidden as well: the pick reaches the laminate.
        viewport.set_layer(ViewLayer::Copper(CopperLayer::Top), false);
        assert_eq!(kind(&viewport), Some(BodyKind::Substrate));
        viewport.set_layers(LayerView::default());
        assert_eq!(kind(&viewport), Some(BodyKind::MaskCap));
        Ok(())
    }

    /// The selection and shadows follow the layers: a hidden layer's
    /// highlight blocks and a hidden package's contact shadow are left out.
    #[test]
    fn hidden_layers_drop_their_highlight_and_shadows() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let all: Vec<u64> = viewport
            .model
            .as_ref()
            .map(|m| m.highlight.iter().map(|(i, _, _)| *i).collect())
            .unwrap_or_default();
        viewport.highlight(all);
        let count = |v: &Viewport| blocks(&v.hl_slot).len();
        let shadow = |v: &Viewport| {
            v.sketch_slot
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|s| s.trans.len()))
                .unwrap_or(0)
        };
        let (blocks_all, shadows_all) = (count(&viewport), shadow(&viewport));
        let key = viewport.key;
        viewport.set_layer(ViewLayer::Bodies, false);
        assert!(count(&viewport) < blocks_all);
        assert!(
            shadow(&viewport) < shadows_all,
            "contact shadows go with the bodies"
        );
        assert!(shadow(&viewport) > 0, "the ground shadow stays");
        assert_eq!(viewport.key, key, "the model waits for its repack");
        viewport.set_layers(LayerView::default());
        assert_eq!(
            (count(&viewport), shadow(&viewport)),
            (blocks_all, shadows_all)
        );
        Ok(())
    }

    /// A model that arrives while layers are hidden is shown with them
    /// hidden at once, its vertices moved in place, not packed again.
    #[test]
    fn a_new_model_keeps_the_hidden_layers() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let project = crate::model_scene::tests::demo_project()?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let scene = crate::model_scene::build(model.geometry, &model.stack)?;
        let mut view = LayerView::default();
        view.set_laminate(&scene.stack, false);
        view.set(ViewLayer::Silkscreen(Layer::Top), false);
        let (expected, _, _) = model_scene::pack(&scene.geometry, &[], &view, &scene.stack)?;
        let mut viewport = Viewport::detached();
        viewport.set_layers(view);
        viewport.set_model(scene);
        // The opaque bytes are the view's at once, kept in place; only the
        // material stream, which cannot drop runs, follows from a repack.
        assert_eq!(pbr_bytes(&viewport.slot), expected.tris);
        assert!(viewport.repack.is_some());
        settle(&mut viewport)?;
        assert_eq!(pbr_bytes(&viewport.slot), expected.tris);
        Ok(())
    }

    /// The bounds' corners on screen, as shares of the view (0..1 inside).
    fn corner_shares(viewport: &Viewport, w: f64, h: f64) -> Result<Vec<(f64, f64)>, String> {
        let b = viewport.bounds;
        (0..8)
            .map(|corner| {
                let p = Vec3::new(
                    if corner & 1 == 0 { b.min.x } else { b.max.x },
                    if corner & 2 == 0 { b.min.y } else { b.max.y },
                    if corner & 4 == 0 { b.min.z } else { b.max.z },
                );
                viewport
                    .camera
                    .to_screen(p, w, h, b.diagonal())
                    .map(|(x, y, _)| (x / w, y / h))
                    .ok_or_else(|| "behind the eye".to_string())
            })
            .collect()
    }

    /// Demo run 3: a board made wider than the view is fitted again when
    /// its model arrives; a model of the same size (an edit elsewhere, or
    /// the view zoomed in on purpose) keeps the camera.
    #[test]
    fn a_board_grown_out_of_view_is_fitted_again() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let (w, h) = (1500.0, 800.0);
        let built = |grow: f64| -> Result<ModelScene, Box<dyn std::error::Error>> {
            let mut project = crate::model_scene::tests::demo_project()?;
            let [bw, bh] = project.board_size.to_mm_f64();
            project.board_size =
                sparksmith_core::units::PointNm::from_mm_f64_rounded([bw * grow, bh])?;
            let model = sparksmith_solidcraft::project::build(&project)?;
            Ok(crate::model_scene::build(model.geometry, &model.stack)?)
        };
        let mut viewport = demo()?;
        viewport.aspect = w / h;
        viewport.fit_to(w / h);
        viewport.fit_pending = false;
        let inside = |viewport: &Viewport| -> Result<bool, String> {
            Ok(corner_shares(viewport, w, h)?
                .iter()
                .all(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y)))
        };
        assert!(inside(&viewport)?);
        // The same board again: the camera stays.
        let camera = viewport.camera;
        viewport.set_model(built(1.0)?);
        assert_eq!(viewport.camera, camera);
        // Twice as wide: it would leave the view, so it is fitted.
        let before = viewport.model_bounds;
        viewport.set_model(built(2.0)?);
        assert!(viewport.model_bounds.max.x > before.max.x + 1.0, "grew");
        viewport.fit_to(w / h);
        assert!(inside(&viewport)?);
        // Zoomed in on purpose: a new model of that size keeps the camera.
        viewport.camera.distance *= 0.3;
        let zoomed = viewport.camera;
        viewport.fit_pending = false;
        viewport.set_model(built(2.0)?);
        assert_eq!(viewport.camera, zoomed);
        assert!(!viewport.fit_pending);
        Ok(())
    }

    #[test]
    fn fit_frames_the_whole_board_in_wide_and_narrow_views()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        for (w, h) in [
            (1500.0, 800.0),
            (830.0, 900.0),
            (400.0, 900.0),
            (1600.0, 300.0),
        ] {
            for (yaw, pitch) in [(0.0, 0.6), (0.785, 0.615), (2.0, 1.5), (4.0, -0.4)] {
                viewport.camera.yaw = yaw;
                viewport.camera.pitch = pitch;
                viewport.fit_to(w / h);
                let shares = corner_shares(&viewport, w, h)?;
                let inside = |v: f64| (0.0..=1.0).contains(&v);
                assert!(
                    shares.iter().all(|(x, y)| inside(*x) && inside(*y)),
                    "{w}×{h} at {yaw}/{pitch}: {shares:?}"
                );
                // Snug: the widest corner reaches the margin on one axis.
                let reach = shares
                    .iter()
                    .flat_map(|(x, y)| [(x - 0.5).abs(), (y - 0.5).abs()])
                    .fold(0.0, f64::max);
                assert!(reach > 0.40 && reach <= 0.5, "{w}×{h}: {reach}");
            }
        }
        Ok(())
    }

    #[test]
    fn scrolling_zooms_toward_the_point_under_the_pointer() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        let (w, h) = (800.0, 600.0);
        let (x, y) = (610.0, 220.0);
        let anchor = viewport.surface_point(x, y, w, h).ok_or("no anchor")?;
        let radius = viewport.bounds.diagonal();
        for factor in [0.5, 0.5, 1.7] {
            viewport.camera.zoom_at(factor, Some(anchor));
            let (sx, sy, _) = viewport
                .camera
                .to_screen(anchor, w, h, radius)
                .ok_or("behind the eye")?;
            assert!((sx - x).abs() < 1e-6 && (sy - y).abs() < 1e-6, "{sx}, {sy}");
        }
        Ok(())
    }

    #[test]
    fn the_perspective_view_fits_and_picks_the_part_under_the_pointer()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = demo()?;
        assert!(viewport.camera.fov > 0.0);
        let (w, h) = (800.0, 600.0);
        viewport.fit_to(w / h);
        let radius = viewport.bounds.diagonal();
        for (x, y) in corner_shares(&viewport, w, h)? {
            assert!((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y));
        }
        let model = viewport.model.as_ref().ok_or("no model")?;
        let body = model
            .geometry
            .iter()
            .find(|g| g.kind.is_envelope() && g.min[2] > 1.0)
            .ok_or("no top package")?;
        let item = body.item;
        let top = Vec3::new(
            (body.min[0] + body.max[0]) / 2.0,
            (body.min[1] + body.max[1]) / 2.0,
            body.max[2],
        );
        viewport.camera.target = top;
        let (x, y, _) = viewport
            .camera
            .to_screen(top, w, h, radius)
            .ok_or("behind the eye")?;
        assert_eq!(viewport.pick(x, y, w, h), item);
        let (x, y, _) = viewport
            .camera
            .to_screen(Vec3::new(0.5, 0.5, 1.6), w, h, radius)
            .ok_or("behind the eye")?;
        assert_eq!(viewport.pick(x, y, w, h), None, "laminate has no item");
        assert!(viewport.hit(x, y, w, h).is_some(), "the board is hit");
        viewport.set_layers(LayerView::substrate_hidden(
            true,
            &viewport.model.as_ref().ok_or("no model")?.stack,
        ));
        assert!(
            viewport.hit(x, y, w, h).is_none(),
            "hidden board is not hit"
        );
        Ok(())
    }

    #[test]
    fn bounds_grid_picking_matches_linear_scan_exactly() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut viewport = vias(40)?;
        let (w, h) = (800.0, 600.0);
        // Test across multiple camera poses: isometric, top-down, oblique grazing, bottom.
        let poses = [
            (0.785, 0.615, 60.0),
            (0.0, 1.55, 45.0),
            (1.1, 0.12, 80.0),
            (2.4, -0.5, 65.0),
        ];
        for (yaw, pitch, dist) in poses {
            viewport.camera.yaw = yaw;
            viewport.camera.pitch = pitch;
            viewport.camera.distance = dist;
            for gx in 0..8 {
                for gy in 0..6 {
                    let x = (gx as f64 + 0.5) * w / 8.0;
                    let y = (gy as f64 + 0.5) * h / 6.0;
                    let grid = viewport.hit(x, y, w, h);
                    let linear = viewport.hit_linear(x, y, w, h);
                    assert_eq!(
                        grid.map(|(d, g)| (d.to_bits(), g.item, g.kind)),
                        linear.map(|(d, g)| (d.to_bits(), g.item, g.kind)),
                        "mismatch at pose ({yaw}, {pitch}) pixel ({x}, {y})"
                    );
                }
            }
        }
        // Also verify with a layer hidden and with follow-the-net fade active.
        viewport.set_layer(ViewLayer::Mask(Layer::Top), false);
        for gx in 0..6 {
            let x = (gx as f64 + 0.5) * w / 6.0;
            let y = h * 0.5;
            assert_eq!(
                viewport
                    .hit(x, y, w, h)
                    .map(|(d, g)| (d.to_bits(), g.item, g.kind)),
                viewport
                    .hit_linear(x, y, w, h)
                    .map(|(d, g)| (d.to_bits(), g.item, g.kind))
            );
        }
        Ok(())
    }

    #[test]
    fn ten_thousand_via_bounds_grid_pick_parity_and_speed() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model =
            sparksmith_solidcraft::project::build(&crate::model_scene::tests::via_project(2)?)?;
        let mut geometry = model.geometry;
        let via = geometry
            .iter()
            .find(|g| matches!(g.kind, BodyKind::ViaCopper | BodyKind::ViaBore))
            .and_then(|g| g.item)
            .ok_or("no via")?;
        let bodies: Vec<Geometry> = geometry
            .iter()
            .filter(|g| g.item == Some(via) && g.place.is_some())
            .cloned()
            .collect();
        geometry.retain(|g| g.item != Some(via) || g.place.is_none());
        geometry.retain(|g| !matches!(g.kind, BodyKind::ViaCopper | BodyKind::ViaBore));
        for k in 0..10_000usize {
            let shift = Place([
                [1.0, 0.0, 0.0, (k % 100) as f64 * 1.27],
                [0.0, 1.0, 0.0, (k / 100) as f64 * 1.27],
                [0.0, 0.0, 1.0, 0.0],
            ]);
            for b in &bodies {
                let place = b.place.ok_or("unplaced")?;
                let moved = |p: [f64; 3]| [p[0] + shift.0[0][3], p[1] + shift.0[1][3], p[2]];
                geometry.push(Geometry {
                    item: Some(1_000_000 + k as u64),
                    place: Some(shift.then(&place)),
                    min: moved(b.min),
                    max: moved(b.max),
                    ..b.clone()
                });
            }
        }
        let scene = crate::model_scene::build(geometry, &crate::test_stack()?)?;
        let mut viewport = Viewport::detached();
        viewport.set_model(scene);
        viewport.fit();
        let (w, h) = (800.0, 600.0);

        // Verify exact parity on sampled vias across the 10k grid.
        for idx in [0usize, 137, 5050, 9999] {
            let (item, x, y) = above_via(&mut viewport, idx)?;
            let grid_hit = viewport.hit(x, y, w, h);
            let linear_hit = viewport.hit_linear(x, y, w, h);
            assert_eq!(
                grid_hit.map(|(d, g)| (d.to_bits(), g.item, g.kind)),
                linear_hit.map(|(d, g)| (d.to_bits(), g.item, g.kind)),
                "10k-via pick parity at via {idx}"
            );
            assert_eq!(grid_hit.and_then(|(_, g)| g.item), Some(item));
        }

        // Benchmark 100 picks via BoundsGrid vs linear scan.
        let (_, x, y) = above_via(&mut viewport, 5050)?;
        let t_grid = std::time::Instant::now();
        for _ in 0..100 {
            let _ = viewport.pick(x, y, w, h);
        }
        let grid_us = t_grid.elapsed().as_secs_f64() * 1e6 / 100.0;
        let t_lin = std::time::Instant::now();
        for _ in 0..10 {
            let _ = viewport.hit_linear(x, y, w, h);
        }
        let lin_us = t_lin.elapsed().as_secs_f64() * 1e6 / 10.0;
        eprintln!(
            "10k-via ray pick: BoundsGrid {grid_us:.1} us ({:.3} ms) vs linear {lin_us:.1} us ({:.3} ms)",
            grid_us / 1e3,
            lin_us / 1e3
        );
        Ok(())
    }
}

#[cfg(test)]
mod top_view_tests {
    use super::*;
    use sparksmith_solidcraft::viewport::StandardView;

    /// Run 4, A18: the navigation cube's TOP face, asked from the isometric
    /// view, shows the board as Layout does: its x to the right, its y up.
    /// The same for BOTTOM, as the Bottom view key shows it.
    #[test]
    fn the_cube_s_top_face_shows_the_board_as_layout_does() {
        let gap = |a: Vec3, b: Vec3| {
            let d = a - b;
            d.dot(d).sqrt()
        };
        for (direction, view) in [
            (Vec3::Z, StandardView::Top),
            (-Vec3::Z, StandardView::Bottom),
        ] {
            let mut viewport = Viewport::detached();
            viewport.standard_view(StandardView::Iso);
            viewport.view_from(direction);
            let (right, _, back) = viewport.camera.basis();
            let mut keyed = Viewport::detached();
            keyed.standard_view(view);
            let (keyed_right, _, keyed_back) = keyed.camera.basis();
            assert!(gap(right, keyed_right) < 1e-9, "{view:?}: right {right:?}");
            assert!(gap(back, keyed_back) < 1e-6, "{view:?}: back {back:?}");
        }
        let mut viewport = Viewport::detached();
        viewport.standard_view(StandardView::Iso);
        viewport.view_from(Vec3::Z);
        let (right, ..) = viewport.camera.basis();
        assert!(
            gap(right, Vec3::X) < 1e-9,
            "board x to the right: {right:?}"
        );
    }

    #[test]
    fn studio_prefs_roundtrip_via_settings_json_without_sidecar()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_io::settings::{
            SETTINGS_FILE, UserSettings, Viewport3dSettings, read_settings, write_settings,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);

        // Missing settings.json -> default StudioLight + MacroTent.
        let initial = read_settings(&path)?;
        assert_eq!(
            resolve_viewport_3d_settings(&initial.viewport_3d),
            (
                StudioBackdrop::StudioLight,
                StudioBackdrop::StudioLight.default_studio()
            )
        );

        let mut viewport = Viewport::detached();
        for backdrop in StudioBackdrop::ALL {
            for preset in StudioPreset::ALL {
                viewport.set_backdrop(backdrop);
                viewport.set_studio_preset(preset);
                let settings = UserSettings {
                    viewport_3d: viewport.viewport_3d_settings(),
                    ..UserSettings::default()
                };
                write_settings(&path, &settings)?;
                let loaded = read_settings(&path)?;
                assert_eq!(
                    resolve_viewport_3d_settings(&loaded.viewport_3d),
                    (backdrop, preset)
                );
            }
        }

        // Unknown slugs fall back gracefully to defaults.
        assert_eq!(
            resolve_viewport_3d_settings(&Viewport3dSettings {
                backdrop: "unknown_backdrop".to_owned(),
                studio_preset: "unknown_preset".to_owned(),
            }),
            (
                StudioBackdrop::StudioLight,
                StudioBackdrop::StudioLight.default_studio()
            )
        );

        // No legacy sidecar files created.
        assert!(!dir.path().join("viewport-3d.json").exists());
        assert!(!dir.path().join("interface-prefs.json").exists());
        Ok(())
    }

    /// P2-5: "Dark CAD" backdrop renders dark charcoal even when the UI theme is Light.
    #[test]
    fn dark_cad_backdrop_stays_dark_in_light_theme() {
        let dark_in_light = Viewport::backdrop_gradient(StudioBackdrop::DarkCad, true, false);
        let dark_in_dark = Viewport::backdrop_gradient(StudioBackdrop::DarkCad, true, true);
        let studio_light = Viewport::backdrop_gradient(StudioBackdrop::StudioLight, true, false);
        assert_eq!(dark_in_light, dark_in_dark);
        assert_ne!(dark_in_light, studio_light);
        assert!(
            dark_in_light.0.r() < 80 && dark_in_light.1.r() < 50,
            "Dark CAD must stay dark in Light UI theme: {dark_in_light:?}"
        );
    }
}
