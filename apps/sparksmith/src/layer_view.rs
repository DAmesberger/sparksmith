//! Which board layers the 3D view shows. Display-only: changing it changes
//! the draw lists and picking, never the model geometry. PCB 2D's layer
//! toggles share the overlapping entries (outer copper and silkscreen).
//!
//! The popover on the 3D view's floating navigation bar lists the toggles
//! in the order the layers lie in the board, top to bottom.
//!
//! Markings (founder decision F7) are display-only decals on the component
//! bodies: only the appearance kind [`BodyKind::Marking`] maps to their
//! toggle, and no saved body has it. They are drawn while
//! [`LayerView::shows_markings`]: hiding the bodies hides them too.
//!
//! The Board interface entry (finding 18 of the fourth E2E run) is not
//! a layer of the model: it shows the board interface's datums painted
//! over the view, off by default, one setting with PCB 2D's entry. It is
//! kept beside the [`LayerView`], so turning it never repacks or rebuilds
//! anything.
use crate::shell;
use egui::{Align2, FontId, Sense, Ui, pos2, vec2};
use sparksmith_core::{CopperLayer, Layer};
use sparksmith_solidcraft::material::BodyKind;
use sparksmith_solidcraft::scene::Geometry;
use sparksmith_solidcraft::stack::{Slot, Stack};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, Container, Surface};
use std::collections::{BTreeMap, BTreeSet};

/// Width of the layer popover's content.
const POPOVER_WIDTH: f32 = 280.0;
/// Height of a caption row in the popover.
const CAPTION_HEIGHT: f32 = 22.0;

/// One toggle of the 3D layer popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ViewLayer {
    /// Component bodies, leads, terminations and solder.
    Bodies,
    /// The display-only marking decals on the bodies (top marks, value
    /// codes, polarity marks and bands). Never saved, never fabricated.
    Markings,
    Silkscreen(Layer),
    Mask(Layer),
    Copper(CopperLayer),
    /// One dielectric of the laminate, counted from the top
    /// ([`Stack::dielectrics`]): its slabs, the laminate a mask opening on
    /// its outer face shows, and its slice of the routed edge (its band
    /// and the foil line in it). The stack peels one of these at a time.
    Dielectric(usize),
    /// A laminate body not divided by dielectric (no
    /// [`Geometry::dielectric`]): no toggle of its own, it is drawn while
    /// every dielectric is.
    Substrate,
    Vias,
}

impl ViewLayer {
    /// The toggle's label in the popover.
    pub fn label(self) -> String {
        let side = |side: Layer| match side {
            Layer::Top => "Top",
            Layer::Bottom => "Bottom",
        };
        match self {
            Self::Bodies => "Components".into(),
            Self::Markings => "Markings".into(),
            Self::Silkscreen(s) => format!("{} silkscreen", side(s)),
            Self::Mask(s) => format!("{} solder mask", side(s)),
            Self::Copper(layer) => format!("{} copper", layer.name()),
            Self::Dielectric(index) => format!("Dielectric {}", index.saturating_add(1)),
            Self::Substrate => "Substrate".into(),
            Self::Vias => "Vias".into(),
        }
    }

    /// The toggle's label on a board of `stack`: a board of one dielectric
    /// calls it the substrate.
    pub fn label_on(self, stack: &Stack) -> String {
        match self {
            Self::Dielectric(_) if stack.dielectrics().len() == 1 => "Substrate".into(),
            layer => layer.label(),
        }
    }

    /// The popover's toggles for a board of `stack`, in the order the
    /// layers lie: components and their markings, the stack's films and
    /// foils top to bottom (a finish shows with its copper), each
    /// dielectric between the foils either side of it, then the vias that
    /// pass through it all.
    pub fn stack(stack: &Stack) -> Vec<ViewLayer> {
        let mut out = vec![Self::Bodies, Self::Markings];
        let mut push = |layer: ViewLayer| {
            if !out.contains(&layer) {
                out.push(layer);
            }
        };
        for (slot, _) in stack.slots() {
            match *slot {
                // Each inner foil lies at the top of its dielectric: listed
                // with it, below.
                Slot::Copper(layer) if layer.side().is_none() => {}
                Slot::Substrate => {
                    for (index, (_, foil)) in stack.dielectrics().iter().enumerate() {
                        if let Some(foil) = foil {
                            push(Self::Copper(*foil));
                        }
                        push(Self::Dielectric(index));
                    }
                }
                slot => push(Self::from(slot)),
            }
        }
        push(Self::Vias);
        out
    }

    /// The toggle a body belongs to: its kind's ([`Self::of`]), and for a
    /// laminate body its dielectric's.
    pub fn of_body(geometry: &Geometry) -> Self {
        match (Self::of(geometry.kind, geometry.layer), geometry.dielectric) {
            (Self::Substrate, Some(index)) => Self::Dielectric(index),
            (layer, _) => layer,
        }
    }

    /// The toggle a body of `kind` on `layer` belongs to: its stack slot's
    /// ([`BodyKind::slot`]). Vias shows every plated hole; the foils'
    /// lines at the routed edge are part of the edge's stackup bands, with
    /// the laminate ([`Self::of_body`] files them under their dielectric).
    pub fn of(kind: BodyKind, layer: Option<CopperLayer>) -> Self {
        Self::from(kind.slot(layer))
    }
}

impl From<Slot> for ViewLayer {
    /// The toggle of a slot: a body's films show with its bodies, a finish
    /// with the copper it plates.
    fn from(slot: Slot) -> Self {
        match slot {
            Slot::Bodies | Slot::BodyFilms => Self::Bodies,
            Slot::Marking => Self::Markings,
            Slot::Silk(side) => Self::Silkscreen(side),
            Slot::Mask(side) => Self::Mask(side),
            Slot::Finish(side) => Self::Copper(side.into()),
            Slot::Copper(layer) => Self::Copper(layer),
            Slot::Substrate => Self::Substrate,
            Slot::Vias => Self::Vias,
        }
    }
}

/// Shared display-only 3D visibility layers for both PCB 3D and Multi-PCB
/// Assembly 3D viewports. Toggling any entry updates draw/overlay state with
/// zero mesh rebuilds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scene3dVisibility {
    /// Boards & populated components (ON by default).
    pub boards_and_components: bool,
    /// Harnesses & interconnects (ON by default).
    pub harnesses_and_interconnects: bool,
    /// Translucent ghosted mating plug + cable overmold + insertion-sweep
    /// envelopes on external `MatingPort`s (OFF by default).
    pub mating_plug_envelopes: bool,
    /// 3D `MatingPort` axis gizmos (OFF by default).
    pub port_gizmos: bool,
    /// 3D keepout clearance envelopes (OFF by default).
    pub keepouts: bool,
    /// 3D dimensions & measurement witness lines (ON by default).
    pub dimensions: bool,
}

impl Default for Scene3dVisibility {
    fn default() -> Self {
        Self {
            boards_and_components: true,
            harnesses_and_interconnects: true,
            mating_plug_envelopes: false,
            port_gizmos: false,
            keepouts: false,
            dimensions: true,
        }
    }
}

impl Scene3dVisibility {
    /// Whether any default-ON visibility layer is currently hidden.
    pub fn hides_any(self) -> bool {
        !self.boards_and_components || !self.harnesses_and_interconnects || !self.dimensions
    }

    /// Whether any default-OFF inspection overlay layer is currently shown.
    pub fn has_overlays(self) -> bool {
        self.mating_plug_envelopes || self.port_gizmos || self.keepouts
    }
}

/// The hidden layers; everything else is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayerView {
    hidden: BTreeSet<ViewLayer>,
    /// The X-ray look: the shown copper and vias drawn see-through
    /// ([`Self::x_ray`]), kept while single layers are toggled.
    see_through: bool,
    /// Shared high-level 3D visibility layers (boards/components, harnesses,
    /// mating plug envelopes, port gizmos, keepouts, dimensions).
    scene: Scene3dVisibility,
}

impl LayerView {
    #[cfg(test)]
    /// The view the old substrate toggle gave: the laminate (every
    /// dielectric of `stack`) and both masks hidden together, or nothing
    /// hidden.
    pub fn substrate_hidden(hidden: bool, stack: &Stack) -> Self {
        let mut view = Self::default();
        view.set_laminate(stack, !hidden);
        for side in [Layer::Top, Layer::Bottom] {
            view.set(ViewLayer::Mask(side), !hidden);
        }
        view
    }

    /// X-ray: only the copper and vias, every film, the laminate, the
    /// components and their markings hidden, and the copper drawn
    /// see-through, so the stackup's copper shows layer over layer.
    pub fn x_ray(stack: &Stack) -> Self {
        let mut view = Self::default();
        for side in [Layer::Top, Layer::Bottom] {
            view.set(ViewLayer::Mask(side), false);
            view.set(ViewLayer::Silkscreen(side), false);
        }
        view.set_laminate(stack, false);
        view.set(ViewLayer::Bodies, false);
        view.set(ViewLayer::Markings, false);
        view.see_through = true;
        view
    }

    /// Show or hide every dielectric of `stack`: the whole laminate.
    pub fn set_laminate(&mut self, stack: &Stack, visible: bool) {
        for index in 0..stack.dielectrics().len() {
            self.set(ViewLayer::Dielectric(index), visible);
        }
    }

    /// Only one copper layer (and nothing else) shows.
    #[cfg(test)]
    pub fn only(copper: CopperLayer, stack: &Stack) -> Self {
        let mut view = Self::default();
        for layer in ViewLayer::stack(stack) {
            view.set(layer, layer == ViewLayer::Copper(copper));
        }
        view
    }

    /// Whether any layer is hidden or the copper is drawn see-through.
    pub fn hides_any(&self) -> bool {
        !self.hidden.is_empty() || self.see_through || self.scene.hides_any()
    }

    /// Shared 3D visibility layer toggles.
    pub fn scene_visibility(&self) -> Scene3dVisibility {
        self.scene
    }

    /// Toggle `Boards & Components` visibility (display-only; zero mesh rebuild).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_boards_and_components(&mut self, visible: bool) {
        self.scene.boards_and_components = visible;
    }

    /// Whether `Mating Connectors & Plug Envelopes` overlay is shown (OFF by default).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn mating_plug_envelopes(&self) -> bool {
        self.scene.mating_plug_envelopes
    }

    /// Toggle `Mating Connectors & Plug Envelopes` overlay (OFF by default).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_mating_plug_envelopes(&mut self, visible: bool) {
        self.scene.mating_plug_envelopes = visible;
    }

    /// Whether 3D `Dimensions` are shown (ON by default).
    pub fn dimensions(&self) -> bool {
        self.scene.dimensions
    }

    /// Whether the shown copper and vias are drawn see-through (X-ray).
    pub fn see_through(&self) -> bool {
        self.see_through
    }

    /// Whether `layer`'s toggle is on; the undivided laminate
    /// ([`ViewLayer::Substrate`]) is while no dielectric is hidden.
    pub fn visible(&self, layer: ViewLayer) -> bool {
        match layer {
            ViewLayer::Substrate => !self
                .hidden
                .iter()
                .any(|l| matches!(l, ViewLayer::Dielectric(_))),
            layer => !self.hidden.contains(&layer),
        }
    }

    /// Whether any of `stack`'s dielectrics shows: some of the board is
    /// left to stand on.
    pub fn shows_laminate(&self, stack: &Stack) -> bool {
        (0..stack.dielectrics().len()).any(|i| self.visible(ViewLayer::Dielectric(i)))
    }

    /// Turn `layer`'s toggle on or off. The undivided laminate has no
    /// toggle of its own ([`Self::set_laminate`] sets every dielectric).
    pub fn set(&mut self, layer: ViewLayer, visible: bool) {
        if layer == ViewLayer::Substrate {
            return;
        }
        if visible {
            self.hidden.remove(&layer);
            // A film, the laminate or the parts back on the board end the
            // X-ray look: the copper is solid again under them.
            if !matches!(layer, ViewLayer::Copper(_) | ViewLayer::Vias) {
                self.see_through = false;
            }
        } else {
            self.hidden.insert(layer);
        }
    }

    /// Whether a body is drawn and pickable.
    pub fn shows(&self, geometry: &Geometry) -> bool {
        self.draws(ViewLayer::of_body(geometry))
    }

    /// Whether the bodies of `layer` are drawn: its toggle shown, and for
    /// the markings also the bodies they sit on ([`Self::visible`] is the
    /// toggle alone, as the popover shows it).
    pub fn draws(&self, layer: ViewLayer) -> bool {
        if !self.scene.boards_and_components {
            return false;
        }
        match layer {
            ViewLayer::Markings => self.shows_markings(),
            layer => self.visible(layer),
        }
    }

    /// Whether the marking decals are drawn: their own toggle and the
    /// bodies they sit on both shown. Display only, so turning it changes
    /// what is drawn and never rebuilds a model or a decal.
    pub fn shows_markings(&self) -> bool {
        self.visible(ViewLayer::Markings) && self.visible(ViewLayer::Bodies)
    }
}

/// Interactive 3D linked `.sc` enclosure controls embedded inside the 3D Layers
/// popover (`Off | X-Ray | Solid`), plus missing-file warning & `Unlink` action.
pub struct EnclosurePopoverControls<'a> {
    pub mode: &'a mut crate::model_scene::MechanicalDisplayMode,
    /// Unreadable or missing linked `.sc` paths (if any), surfaced as a clear warning.
    pub missing_files: &'a [String],
    /// Set to `true` when the user clicks `Unlink` to detach the linked enclosure.
    pub unlink_clicked: &'a mut bool,
}

/// Interactive 3D PDN heatmap controls embedded inside the 3D Layers popover.
pub struct PdnPopoverControls<'a> {
    pub mode: &'a mut crate::pdn_heatmap::PdnOverlayMode,
    pub copper_model: &'a mut crate::pdn_heatmap::CopperModel,
    pub show_all_nets: &'a mut bool,
    pub hidden_signal_count: usize,
    pub selected_rail: &'a mut Option<sparksmith_core::Id>,
    pub rails: &'a [(sparksmith_core::Id, String)],
}

/// Interactive 3D Follow-the-Net HDR glow preset controls embedded inside the
/// 3D Layers popover (`Molten Copper` | `Champagne Gold` | `Luminous Silver`).
pub struct FollowGlowPopoverControls<'a> {
    pub preset: &'a mut crate::pcb_renderer::FollowNetGlowPreset,
}

/// Interactive 3D Studio backdrop & lighting controls embedded inside the 3D
/// Layers & View popover (`Dark CAD` | `Studio Light` | `Studio Dark` and
/// `Macro Tent` | `Contrast` | `Product` | `Soft`).
pub struct StudioPopoverControls<'a> {
    pub realistic: bool,
    pub backdrop: &'a mut crate::lighting::StudioBackdrop,
    pub studio_preset: &'a mut crate::pcb_renderer::StudioPreset,
    pub export_studio_render: &'a mut bool,
}

/// The navigation bar's layer button and its popover of toggles for a
/// board of `stack` and the Board interface entry `interface`, with
/// the follow-the-net toggle `follow` (labelled
/// `follow_label`, its shortcut in it) and optional PDN Heatmap controls under
/// them. Returns whether `view` changed. The button is outlined while a layer
/// is hidden, the net is followed, or a PDN heatmap is active. The popover
/// opens at the left of the 3D view `canvas`, above its hint line, so the board
/// stays in sight while layers are toggled; it is never taller than the view
/// and scrolls when it would be.
#[allow(clippy::too_many_arguments)]
pub fn button(
    ui: &mut Ui,
    view: &mut LayerView,
    stack: &Stack,
    interface: &mut bool,
    plan_overlays: Option<&mut BTreeMap<CopperLayer, bool>>,
    follow: &mut bool,
    follow_label: &str,
    mut follow_glow: Option<FollowGlowPopoverControls<'_>>,
    explode: &mut f32,
    mut enclosure: Option<EnclosurePopoverControls<'_>>,
    mut pdn: Option<PdnPopoverControls<'_>>,
    mut studio: Option<StudioPopoverControls<'_>>,
    canvas: egui::Rect,
) -> bool {
    let t = Tokens::get();
    let response = shell::icon_button(ui, "eye", "Layers", true);
    let any_plan = plan_overlays
        .as_ref()
        .is_some_and(|m| m.values().any(|&shown| shown));
    let enclosure_active = enclosure
        .as_ref()
        .is_some_and(|e| *e.mode != crate::model_scene::MechanicalDisplayMode::Hidden);
    let pdn_active = pdn
        .as_ref()
        .is_some_and(|p| *p.mode != crate::pdn_heatmap::PdnOverlayMode::Off);
    if view.hides_any()
        || view.scene.has_overlays()
        || *follow
        || any_plan
        || enclosure_active
        || pdn_active
        || *explode > 0.0
    {
        ui.painter().rect_stroke(
            response.rect,
            t.radius_sm,
            egui::Stroke::new(1.0, t.accent),
            egui::StrokeKind::Inside,
        );
    }
    let mut changed = false;
    let (anchor, max_height) = popover_place(canvas);
    Container::new(ui.ctx(), Surface::Popup)
        .menu(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .anchor(anchor)
        .align(egui::RectAlign::TOP_START)
        .align_alternatives(&[])
        .gap(0.0)
        .show(|ui| {
            let show_studio_export = studio.as_ref().is_some_and(|s| s.realistic);
            let footer_h = if show_studio_export {
                t.control_height + t.space_12
            } else {
                0.0
            };
            let scroll_max_h = (max_height - footer_h).max(t.control_height * 4.0);
            ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
            egui::ScrollArea::vertical()
                .id_salt("layer-popover")
                .min_scrolled_height(scroll_max_h)
                .max_height(scroll_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    crate::kit::form(ui, |ui| {
                        let inner_w = POPOVER_WIDTH - t.space_8;
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        changed = popover_with_plan(ui, view, stack, interface, plan_overlays);
                        changed |= scene_visibility_rows(ui, &mut view.scene, false);
                        if let Some(enc) = enclosure.as_mut() {
                            enclosure_row(ui, enc);
                        }
                        explode_row(ui, explode);
                        follow_row(ui, follow, follow_label);
                        if let Some(glow) = follow_glow.as_mut() {
                            follow_glow_row(ui, glow.preset);
                        }
                        if let Some(studio_controls) = studio.as_mut() {
                            studio_rows(ui, studio_controls);
                        }
                        if let Some(pdn_controls) = pdn.as_mut() {
                            pdn_heatmap_rows(ui, pdn_controls);
                        }
                        ui.add_space(t.space_8);
                    });
                });
            if let Some(studio_controls) = studio.as_mut()
                && studio_controls.realistic
            {
                crate::kit::rule(ui);
                ui.add_space(t.space_4);
                ui.horizontal(|ui| {
                    if sparksmith_ui::ui_kit::button(
                        ui,
                        "Export Studio Render…",
                        sparksmith_ui::ui_kit::Button::Normal,
                    )
                    .clicked()
                    {
                        *studio_controls.export_studio_render = true;
                        ui.close();
                    }
                });
            }
        });
    changed
}

/// Where the layer popover of a 3D view `canvas` opens: the corner its
/// bottom-left sits on (at the view's left, above the hint line and the
/// navigation bar) and the most height its content may take before it
/// scrolls, the view's height above that corner less a margin and the
/// popup's padding.
fn popover_place(canvas: egui::Rect) -> (egui::Rect, f32) {
    let t = Tokens::get();
    let margin = t.space_8;
    let bottom = (canvas.bottom() - crate::kit::navigation_band()).max(canvas.top());
    let corner = pos2(canvas.left() + margin, bottom);
    let padding = 4.0 * t.space_8;
    let height = (bottom - canvas.top() - margin - padding).max(t.control_height);
    (egui::Rect::from_min_max(corner, corner), height)
}

/// Shared selectable 3D Visibility Layer toggles used by both PCB 3D and
/// Multi-PCB Assembly 3D viewports (zero mesh rebuilds!). Returns `true`
/// when `Boards & Components` or `Harnesses & Interconnects` changed.
pub fn scene_visibility_rows(
    ui: &mut Ui,
    vis: &mut Scene3dVisibility,
    show_harnesses_toggle: bool,
) -> bool {
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "3D Visibility",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    let mut geometry_changed = false;
    geometry_changed |=
        crate::kit::check(ui, "Boards & Components", &mut vis.boards_and_components);
    if show_harnesses_toggle {
        geometry_changed |= crate::kit::check(
            ui,
            "Harnesses & Interconnects",
            &mut vis.harnesses_and_interconnects,
        );
    }
    let _ = crate::kit::check(
        ui,
        "Mating Connectors & Plug Envelopes",
        &mut vis.mating_plug_envelopes,
    );
    let _ = crate::kit::check(ui, "Port Gizmos", &mut vis.port_gizmos);
    let _ = crate::kit::check(ui, "Keepouts", &mut vis.keepouts);
    let _ = crate::kit::check(ui, "Dimensions", &mut vis.dimensions);
    geometry_changed
}

/// Inline selectable pills for the 3 HDR metallic Follow-the-Net glow presets
/// (`Molten Copper` | `Champagne Gold` | `Luminous Silver`).
pub fn follow_glow_row(ui: &mut Ui, preset: &mut crate::pcb_renderer::FollowNetGlowPreset) -> bool {
    use crate::pcb_renderer::FollowNetGlowPreset;
    let t = Tokens::get();
    let mut changed = false;
    ui.add_space(t.space_2);
    ui.label(
        egui::RichText::new("Net glow preset")
            .font(FontId::proportional(t.font_small))
            .color(t.text_dim),
    );
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
        for candidate in FollowNetGlowPreset::ALL {
            if popover_pill(ui, *preset == candidate, candidate.label()).clicked()
                && *preset != candidate
            {
                *preset = candidate;
                changed = true;
            }
        }
    });
    changed
}

fn enclosure_row(ui: &mut Ui, enc: &mut EnclosurePopoverControls<'_>) {
    use crate::model_scene::MechanicalDisplayMode as M;
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "Enclosure / Mechanical",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_4;
        for (mode, label) in [(M::Solid, "Solid"), (M::XRay, "X-Ray"), (M::Hidden, "Off")] {
            if popover_pill(ui, *enc.mode == mode, label).clicked() {
                *enc.mode = mode;
            }
        }
        ui.add_space(t.space_4);
        if ui_kit::button(ui, "Unlink", Button::Small)
            .on_hover_text("Unlink the attached SolidCraft enclosure design")
            .clicked()
        {
            *enc.unlink_clicked = true;
            ui.close();
        }
    });
    if !enc.missing_files.is_empty() {
        let joined = enc.missing_files.join(", ");
        crate::kit::warning_row(ui, &format!("Missing linked enclosure file: {joined}"));
    }
    crate::kit::hint(
        ui,
        "Linked SolidCraft enclosure overlay (Alt picks front wall in X-Ray)",
        "",
    );
}

/// The popover's Explode slider: how far apart the layers are drawn,
/// from flat (0) to [`crate::viewport::EXPLODE_GAP_MM`] between
/// neighbouring layers (1). Beta.2 QA BUG-S4-06: the stack peeled only by
/// its checks. A view setting, as the layer toggles are: it moves the
/// cached meshes and never rebuilds the model.
fn explode_row(ui: &mut Ui, explode: &mut f32) -> bool {
    let changed = crate::kit::slider_row(ui, "Explode", explode, 0.0..=1.0, |v| {
        if v <= 0.0 {
            "Off".to_owned()
        } else {
            format!("{:.1} mm", v * crate::viewport::EXPLODE_GAP_MM)
        }
    });
    *explode = explode.clamp(0.0, 1.0);
    changed
}

/// The popover's View caption and the follow-the-net check. Returns
/// whether it was toggled.
fn follow_row(ui: &mut Ui, follow: &mut bool, label: &str) -> bool {
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "View",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    let changed = crate::kit::check(ui, label, follow);
    crate::kit::hint(ui, "The selected net stays solid, the rest see-through", "");
    changed
}

/// A crisp inline toggle pill for the Layers popover that never triggers
/// `Popup::menu`'s automatic menu-item close on click.
fn popover_pill(ui: &mut Ui, selected: bool, label: &str) -> egui::Response {
    let t = Tokens::get();
    let font = FontId::proportional(t.font_small);
    let color = if selected { t.text } else { t.text_dim };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, color);
    let pad = vec2(t.space_8, t.space_4);
    let size = vec2(
        galley.size().x + 2.0 * pad.x,
        (galley.size().y + 2.0 * pad.y).max(22.0),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::Role::Button, true, label);
        info.selected = Some(selected);
        info
    });
    let fill = if selected {
        t.selected_bg
    } else if response.hovered() {
        t.nav_hover
    } else {
        t.control_fill
    };
    let stroke = if selected {
        egui::Stroke::new(1.0, t.accent)
    } else {
        t.control_border_stroke(t.control_border)
    };
    ui.painter()
        .rect(rect, t.radius_sm, fill, stroke, egui::StrokeKind::Inside);
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        color,
    );
    response
}

/// The popover's Studio caption, switchable studio floor/backdrop pills
/// (`Dark CAD` | `Studio Light` | `Studio Dark`), and 256³ Studio IBL preset
/// pills (`Macro Tent` | `Contrast` | `Product` | `Soft`).
fn studio_rows(ui: &mut Ui, studio: &mut StudioPopoverControls<'_>) {
    use crate::lighting::StudioBackdrop;
    use crate::pcb_renderer::StudioPreset;
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "Studio",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    ui.label(
        egui::RichText::new("Backdrop")
            .font(FontId::proportional(t.font_small))
            .color(t.text_dim),
    );
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
        for mode in StudioBackdrop::ALL {
            if popover_pill(ui, *studio.backdrop == mode, mode.label()).clicked()
                && *studio.backdrop != mode
            {
                *studio.backdrop = mode;
            }
        }
    });
    if studio.realistic {
        ui.add_space(t.space_4);
        ui.label(
            egui::RichText::new("Lighting")
                .font(FontId::proportional(t.font_small))
                .color(t.text_dim),
        );
        for chunk in StudioPreset::ALL.chunks(2) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
                for &preset in chunk {
                    if popover_pill(ui, *studio.studio_preset == preset, preset.label()).clicked() {
                        *studio.studio_preset = preset;
                    }
                }
            });
        }
    }
    crate::kit::hint(
        ui,
        "Tack-sharp studio shadows, GTAO and softbox lighting",
        "",
    );
}

/// The popover's PDN Heatmap caption, inline mode selector, and inline
/// power-rail selector. Inline toggle pills avoid nested popups inside
/// the Layers popover (Beta.2 QA S4-07), so switching mode or rail always
/// works in a single click on every platform/compositor.
fn pdn_heatmap_rows(ui: &mut Ui, pdn: &mut PdnPopoverControls<'_>) {
    use crate::pdn_heatmap::PdnOverlayMode;
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "PDN Heatmap",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    let mode_options = [
        (PdnOverlayMode::Off, PdnOverlayMode::Off.label()),
        (
            PdnOverlayMode::VoltageDrop,
            PdnOverlayMode::VoltageDrop.label(),
        ),
        (
            PdnOverlayMode::CurrentDensity,
            PdnOverlayMode::CurrentDensity.label(),
        ),
    ];
    ui.label(
        egui::RichText::new("Mode")
            .font(FontId::proportional(t.font_small))
            .color(t.text_dim),
    );
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
        for (mode, label) in &mode_options[..2] {
            if popover_pill(ui, *pdn.mode == *mode, label).clicked() {
                *pdn.mode = *mode;
            }
        }
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
        let (mode, label) = mode_options[2];
        if popover_pill(ui, *pdn.mode == mode, label).clicked() {
            *pdn.mode = mode;
        }
    });
    if *pdn.mode != PdnOverlayMode::Off {
        ui.add_space(t.space_4);
        ui.label(
            egui::RichText::new("Copper model")
                .font(FontId::proportional(t.font_small))
                .color(t.text_dim),
        );
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
            for (model, label) in [
                (
                    crate::pdn_heatmap::CopperModel::ActualCopper,
                    "Actual copper",
                ),
                (
                    crate::pdn_heatmap::CopperModel::HypotheticalPlane,
                    "Hypothetical plane",
                ),
            ] {
                if popover_pill(ui, *pdn.copper_model == model, label).clicked() {
                    *pdn.copper_model = model;
                }
            }
        });
    }
    if *pdn.mode != PdnOverlayMode::Off && !pdn.rails.is_empty() {
        let current = pdn
            .selected_rail
            .filter(|id| pdn.rails.iter().any(|(r, _)| r == id))
            .unwrap_or(pdn.rails[0].0);
        if pdn.selected_rail.is_none() {
            *pdn.selected_rail = Some(current);
        }
        ui.add_space(t.space_4);
        ui.label(
            egui::RichText::new("Power rail")
                .font(FontId::proportional(t.font_small))
                .color(t.text_dim),
        );
        for chunk in pdn.rails.chunks(3) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
                for (rail_id, rail_name) in chunk {
                    if popover_pill(ui, current == *rail_id, rail_name).clicked() {
                        *pdn.selected_rail = Some(*rail_id);
                    }
                }
            });
        }
        if pdn.hidden_signal_count > 0 || *pdn.show_all_nets {
            let toggle_label = if pdn.hidden_signal_count > 0 && !*pdn.show_all_nets {
                format!("Show all nets (+{})", pdn.hidden_signal_count)
            } else {
                "Show all nets".to_owned()
            };
            let _ = crate::kit::check(ui, &toggle_label, pdn.show_all_nets);
        }
    }
    crate::kit::hint(
        ui,
        "Solves planar IR drop and current density off-thread",
        "",
    );
}

/// Most copper rows a layer list shows before it scrolls.
const COPPER_ROWS: u8 = 10;

/// `len` copper layer rows, top to bottom; past [`COPPER_ROWS`] they
/// scroll within that height, so a many-layer board's list stays on
/// screen. Every row stays reachable.
pub fn copper_rows(ui: &mut Ui, len: usize, mut row: impl FnMut(&mut Ui, usize)) {
    if len <= usize::from(COPPER_ROWS) {
        for index in 0..len {
            row(ui, index);
        }
        return;
    }
    let t = Tokens::get();
    let height = t.control_height + t.space_4;
    egui::ScrollArea::vertical()
        .id_salt("copper-rows")
        .max_height(height * f32::from(COPPER_ROWS))
        .show(ui, |ui| {
            for index in 0..len {
                row(ui, index);
            }
        });
}

/// The popover's content: a caption, one check per layer, the Board
/// interface entry and Show all. Returns whether `view` changed; the
/// interface entry changes `interface` only.
#[cfg_attr(not(test), allow(dead_code))]
fn popover(ui: &mut Ui, view: &mut LayerView, stack: &Stack, interface: &mut bool) -> bool {
    popover_with_plan(ui, view, stack, interface, None)
}

/// The popover's content with optional independent per-copper-layer `"Plan"`
/// overlay toggles (display-only; never mutates `view` or rebuilds 3D meshes).
fn popover_with_plan(
    ui: &mut Ui,
    view: &mut LayerView,
    stack: &Stack,
    interface: &mut bool,
    mut plan_overlays: Option<&mut BTreeMap<CopperLayer, bool>>,
) -> bool {
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), CAPTION_HEIGHT), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + t.space_4, rect.center().y),
        Align2::LEFT_CENTER,
        "Layers",
        FontId::proportional(t.font_caption),
        t.text_dim,
    );
    let mut changed = false;
    let mut toggle = |ui: &mut Ui, layer: ViewLayer| {
        if let ViewLayer::Copper(copper) = layer
            && let Some(overlays) = plan_overlays.as_deref_mut()
        {
            ui.push_id(("layer-copper-row", copper), |ui| {
                ui.horizontal(|ui| {
                    let mut shown = view.visible(layer);
                    if crate::kit::check(ui, &layer.label_on(stack), &mut shown) {
                        view.set(layer, shown);
                        changed = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let plan_shown = overlays.entry(copper).or_insert(false);
                        crate::kit::check(ui, "Plan", plan_shown);
                    });
                });
            });
            return;
        }
        let mut shown = view.visible(layer);
        if crate::kit::check(ui, &layer.label_on(stack), &mut shown) {
            view.set(layer, shown);
            changed = true;
        }
    };
    // The films above, the copper and laminate (scrolled on a many-layer
    // board), the films below and the vias.
    let layers = ViewLayer::stack(stack);
    let first = layers
        .iter()
        .position(|l| matches!(l, ViewLayer::Copper(_)))
        .unwrap_or(layers.len());
    let last = layers
        .iter()
        .rposition(|l| matches!(l, ViewLayer::Copper(_)))
        .map_or(first, |i| i + 1);
    let (above, rest) = layers.split_at(first.min(layers.len()));
    let (board, below) = rest.split_at(last.saturating_sub(first).min(rest.len()));
    for layer in above {
        toggle(ui, *layer);
    }
    copper_rows(ui, board.len(), |ui, index| {
        if let Some(layer) = board.get(index) {
            toggle(ui, *layer);
        }
    });
    for layer in below {
        toggle(ui, *layer);
    }
    crate::kit::check(ui, "Board interface", interface);
    ui.horizontal(|ui| {
        let x_ray = LayerView::x_ray(stack);
        let preset = ui_kit::button(ui, "X-ray", Button::Enabled(*view != x_ray))
            .on_hover_text("Show only the copper layers and vias, through the board");
        if preset.clicked() && *view != x_ray {
            *view = x_ray;
            changed = true;
        }
        let all = ui_kit::button(ui, "Show all", Button::Enabled(view.hides_any()));
        if all.clicked() && view.hides_any() {
            *view = LayerView::default();
            changed = true;
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn four() -> Result<Stack, String> {
        crate::test_materials()?;
        let stackup = sparksmith_core::Stackup::preset(4).map_err(|e| e.to_string())?;
        Stack::of(&stackup, sparksmith_core::PadFinish::default()).map_err(|e| e.to_string())
    }

    #[test]
    fn the_substrate_view_hides_exactly_the_board_level_bodies() -> Result<(), String> {
        let four = four()?;
        let view = LayerView::substrate_hidden(true, &four);
        for kind in BodyKind::ALL {
            for layer in [None, Some(CopperLayer::Top), Some(CopperLayer::Bottom)] {
                let shown = view.visible(ViewLayer::of(kind, layer));
                assert_eq!(
                    shown,
                    !(kind.is_board()
                        || kind == BodyKind::EdgeDielectric
                        || kind == BodyKind::EdgeCopper),
                    "{kind:?}"
                );
            }
        }
        assert_eq!(
            LayerView::substrate_hidden(false, &four),
            LayerView::default()
        );
        Ok(())
    }

    /// One dielectric hidden hides its laminate bodies and no other
    /// dielectric's; a laminate body of no dielectric shows only while
    /// every dielectric does, and has no toggle of its own.
    #[test]
    fn a_dielectric_hides_only_its_own_laminate() -> Result<(), String> {
        let four = four()?;
        let mut view = LayerView::default();
        view.set(ViewLayer::Dielectric(1), false);
        for index in 0..four.dielectrics().len() {
            assert_eq!(view.visible(ViewLayer::Dielectric(index)), index != 1);
        }
        assert!(!view.visible(ViewLayer::Substrate));
        assert!(view.shows_laminate(&four));
        view.set(ViewLayer::Substrate, true);
        assert!(!view.visible(ViewLayer::Substrate), "no toggle of its own");
        view.set_laminate(&four, false);
        assert!(!view.shows_laminate(&four));
        view.set_laminate(&four, true);
        assert_eq!(view, LayerView::default());
        Ok(())
    }

    #[test]
    fn the_popover_lists_every_layer_once_in_board_order() -> Result<(), String> {
        let four = four()?;
        let copper = [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Bottom,
        ];
        let stack = ViewLayer::stack(&four);
        let names: Vec<String> = stack.iter().map(|l| l.label()).collect();
        assert_eq!(
            names,
            [
                "Components",
                "Markings",
                "Top silkscreen",
                "Top solder mask",
                "Top copper",
                "Dielectric 1",
                "Inner 1 copper",
                "Dielectric 2",
                "Inner 2 copper",
                "Dielectric 3",
                "Bottom copper",
                "Bottom solder mask",
                "Bottom silkscreen",
                "Vias",
            ]
        );
        // Every body kind on every layer of the board has its toggle: a
        // laminate body its dielectric's.
        for kind in BodyKind::ALL {
            for layer in copper.iter().copied().map(Some).chain([None]) {
                let toggle = ViewLayer::of(kind, layer);
                if toggle == ViewLayer::Substrate {
                    for index in 0..four.dielectrics().len() {
                        assert!(stack.contains(&ViewLayer::Dielectric(index)));
                    }
                } else {
                    assert!(stack.contains(&toggle), "{kind:?} on {layer:?}");
                }
            }
        }
        let standard = crate::test_stack()?;
        let two = ViewLayer::stack(&standard);
        assert_eq!(two.len(), stack.len() - 4);
        // A board of one dielectric calls it the substrate.
        let laminate: Vec<String> = two
            .iter()
            .filter(|l| matches!(l, ViewLayer::Dielectric(_)))
            .map(|l| l.label_on(&standard))
            .collect();
        assert_eq!(laminate, ["Substrate"]);
        // Only the films the stackup has: no bottom mask or top legend
        // toggle on a board without them.
        let bare = ViewLayer::stack(
            &Stack::of(
                &sparksmith_core::Stackup {
                    mask_bottom: false,
                    silkscreen_top: false,
                    ..sparksmith_core::Stackup::default()
                },
                sparksmith_core::PadFinish::default(),
            )
            .map_err(|e| e.to_string())?,
        );
        assert_eq!(bare.len(), two.len() - 2);
        assert!(!bare.contains(&ViewLayer::Mask(Layer::Bottom)));
        assert!(!bare.contains(&ViewLayer::Silkscreen(Layer::Top)));
        Ok(())
    }

    /// Where the popover drew `label`, after one frame.
    fn text_at(output: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                _ => None,
            })
    }

    /// The popover's checkboxes start at its left, under the "Layers"
    /// caption, not after an empty label column.
    #[test]
    fn the_popover_checkboxes_start_under_the_caption() -> Result<(), String> {
        let ctx = egui::Context::default();
        let mut view = LayerView::default();
        let stack = crate::test_stack()?;
        let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            popover(ui, &mut view, &stack, &mut false);
        });
        let left = |label: &str| {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => Some(text.pos.x),
                    _ => None,
                })
        };
        let caption = left("Layers").ok_or("no caption")?;
        let row = left("Top solder mask").ok_or("no row")?;
        let t = Tokens::get();
        assert!(
            row - caption < t.form_label_width / 2.0,
            "row text at {row}, caption at {caption}"
        );
        Ok(())
    }

    /// Hover, press and release on `label`; whether the view changed.
    fn click(ctx: &egui::Context, view: &mut LayerView, label: &str) -> Result<bool, String> {
        click_with(ctx, view, &mut false, label)
    }

    /// [`click`] with the Board interface entry `interface`.
    fn click_with(
        ctx: &egui::Context,
        view: &mut LayerView,
        interface: &mut bool,
        label: &str,
    ) -> Result<bool, String> {
        let stack = crate::test_stack()?;
        let mut frame = |view: &mut LayerView, events: Vec<egui::Event>| {
            let mut changed = false;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let output = crate::test_frame::run(ctx, input, |ui| {
                changed = popover(ui, view, &stack, interface)
            });
            (output, changed)
        };
        let (output, _) = frame(view, vec![]);
        let at = text_at(&output, label).ok_or_else(|| format!("no {label}"))?;
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut changed = false;
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![button(true)],
            vec![button(false)],
        ] {
            changed |= frame(view, events).1;
        }
        Ok(changed)
    }

    /// The Board interface entry starts off, turns the overlay on and
    /// off again, and never changes the layers, so the model is not packed
    /// again ([`crate::viewport::Viewport::set_layers`] sees no change).
    #[test]
    fn the_board_interface_entry_toggles_only_the_overlay() -> Result<(), String> {
        let ctx = egui::Context::default();
        let mut view = LayerView::default();
        let mut interface = false;
        for expected in [true, false] {
            let changed = click_with(&ctx, &mut view, &mut interface, "Board interface")?;
            assert!(!changed, "the layers are unchanged");
            assert_eq!(interface, expected);
            assert_eq!(view, LayerView::default());
        }
        Ok(())
    }

    /// The popover's follow-the-net row toggles the preference on and off
    /// again, and leaves the layers as they are.
    #[test]
    fn the_follow_net_row_toggles_following() -> Result<(), String> {
        let ctx = egui::Context::default();
        let label = "Follow net (see-through) (⇧N)";
        let mut follow = false;
        let frame = |follow: &mut bool, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut toggled = false;
            let output =
                crate::test_frame::run(&ctx, input, |ui| toggled = follow_row(ui, follow, label));
            (output, toggled)
        };
        let (output, _) = frame(&mut follow, vec![]);
        assert!(text_at(&output, "View").is_some(), "under a View caption");
        let at = text_at(&output, label).ok_or("no follow row")?;
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for expected in [true, false] {
            let mut toggled = false;
            for events in [
                vec![egui::Event::PointerMoved(at)],
                vec![button(true)],
                vec![button(false)],
            ] {
                toggled |= frame(&mut follow, events).1;
            }
            assert!(toggled);
            assert_eq!(follow, expected);
        }
        Ok(())
    }

    /// Copper on no single layer is the Vias toggle's; X-ray shows only
    /// copper and vias; `only` one copper layer.
    #[test]
    fn plated_barrels_follow_vias_and_x_ray_shows_only_copper() -> Result<(), String> {
        for kind in [
            BodyKind::PadCopper,
            BodyKind::PadFinish,
            BodyKind::CopperTrack,
        ] {
            assert_eq!(ViewLayer::of(kind, None), ViewLayer::Vias);
            assert_eq!(
                ViewLayer::of(kind, Some(CopperLayer::Bottom)),
                ViewLayer::Copper(CopperLayer::Bottom)
            );
        }
        let four = four()?;
        let x_ray = LayerView::x_ray(&four);
        for layer in ViewLayer::stack(&four) {
            let copper = matches!(layer, ViewLayer::Copper(_) | ViewLayer::Vias);
            assert_eq!(x_ray.visible(layer), copper, "{layer:?}");
        }
        assert!(!x_ray.shows_markings());
        let inner = LayerView::only(CopperLayer::Inner(2), &four);
        for layer in ViewLayer::stack(&four) {
            assert_eq!(
                inner.visible(layer),
                layer == ViewLayer::Copper(CopperLayer::Inner(2)),
                "{layer:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_popover_toggles_layers_and_shows_all_again() -> Result<(), String> {
        let ctx = egui::Context::default();
        let mut view = LayerView::default();
        assert!(click(&ctx, &mut view, "Top solder mask")?);
        assert!(!view.visible(ViewLayer::Mask(Layer::Top)));
        assert!(click(&ctx, &mut view, "Substrate")?);
        assert!(!view.visible(ViewLayer::Dielectric(0)));
        assert!(!view.visible(ViewLayer::Substrate));
        assert!(view.visible(ViewLayer::Copper(CopperLayer::Top)));
        assert!(click(&ctx, &mut view, "Show all")?);
        assert_eq!(view, LayerView::default());
        assert!(
            !click(&ctx, &mut view, "Show all")?,
            "nothing hidden: Show all is disabled"
        );
        Ok(())
    }

    /// The Markings toggle hides the decals and nothing else; hiding the
    /// components hides their markings too; only the display-only marking
    /// kind belongs to the toggle, so no saved body is a marking.
    #[test]
    fn the_markings_toggle_hides_only_the_decals() -> Result<(), String> {
        let ctx = egui::Context::default();
        let mut view = LayerView::default();
        assert!(view.shows_markings());
        assert!(click(&ctx, &mut view, "Markings")?);
        assert!(!view.visible(ViewLayer::Markings));
        assert!(!view.shows_markings());
        for kind in BodyKind::ALL {
            for layer in [None, Some(CopperLayer::Top), Some(CopperLayer::Bottom)] {
                let toggle = ViewLayer::of(kind, layer);
                assert_eq!(
                    toggle == ViewLayer::Markings,
                    kind == BodyKind::Marking,
                    "{kind:?}"
                );
                assert_eq!(
                    view.visible(toggle),
                    kind != BodyKind::Marking,
                    "{kind:?} on {layer:?}"
                );
            }
        }
        assert!(BodyKind::Marking.is_appearance(), "never saved");
        assert!(click(&ctx, &mut view, "Markings")?);
        assert!(view.shows_markings());
        assert!(click(&ctx, &mut view, "Components")?);
        assert!(view.visible(ViewLayer::Markings));
        assert!(!view.shows_markings(), "no decals without their bodies");
        assert!(!view.draws(ViewLayer::Markings));
        Ok(())
    }

    /// In a small window the popover opens beside the board, at the 3D
    /// view's left, with its top row inside the view (it scrolls instead
    /// of running off the window), and its last rows are reachable.
    #[test]
    fn the_popover_fits_a_small_view_at_its_side() -> Result<(), String> {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 420.0));
        let canvas = egui::Rect::from_min_max(pos2(220.0, 70.0), pos2(900.0, 420.0));
        let stack = four()?;
        let mut view = LayerView::default();
        let mut follow = false;
        let bar = egui::Rect::from_center_size(
            pos2(canvas.center().x, canvas.bottom() - 30.0),
            vec2(40.0, 36.0),
        );
        let mut frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            crate::test_frame::run(&ctx, input, |ui| {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar));
                button(
                    &mut child,
                    &mut view,
                    &stack,
                    &mut false,
                    None,
                    &mut follow,
                    "Follow",
                    None,
                    &mut 0.0,
                    None,
                    None,
                    None,
                    canvas,
                );
            })
        };
        frame(vec![]);
        let at = bar.center();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(at)]);
        frame(vec![press(true)]);
        frame(vec![press(false)]);
        let mut output = frame(vec![]);
        for _ in 0..3 {
            output = frame(vec![]);
        }
        let caption = text_at(&output, "Layers").ok_or("the popover did not open")?;
        assert!(
            canvas.contains(caption),
            "the top row {caption:?} is inside the view {canvas:?}"
        );
        assert!(
            caption.x < canvas.left() + POPOVER_WIDTH,
            "at the view's side, not over its middle: {caption:?}"
        );
        // Every row drawn lies inside the view: what does not fit scrolls.
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape
                && text.galley.text() != "Layers"
                && clipped.clip_rect.intersects(text.visual_bounding_rect())
            {
                let shown = clipped.clip_rect.intersect(text.visual_bounding_rect());
                assert!(
                    screen.contains_rect(shown),
                    "{:?} drawn off the window at {shown:?}",
                    text.galley.text()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn shared_3d_visibility_defaults_and_boards_toggle_work_without_rebuild() {
        let mut view = LayerView::default();
        let vis = view.scene_visibility();
        assert!(
            vis.boards_and_components,
            "Boards & Components ON by default"
        );
        assert!(
            vis.harnesses_and_interconnects,
            "Harnesses & Interconnects ON by default"
        );
        assert!(
            !vis.mating_plug_envelopes,
            "Mating Connectors & Plug Envelopes MUST be OFF by default"
        );
        assert!(!vis.port_gizmos, "Port Gizmos OFF by default");
        assert!(!vis.keepouts, "Keepouts OFF by default");
        assert!(vis.dimensions, "Dimensions ON by default");
        assert!(view.draws(ViewLayer::Bodies));
        assert!(view.draws(ViewLayer::Copper(CopperLayer::Top)));

        view.set_boards_and_components(false);
        assert!(!view.draws(ViewLayer::Bodies));
        assert!(!view.draws(ViewLayer::Copper(CopperLayer::Top)));
        assert!(view.hides_any());

        view.set_boards_and_components(true);
        view.set_mating_plug_envelopes(true);
        assert!(view.mating_plug_envelopes());
        assert!(view.scene_visibility().has_overlays());
    }
}
