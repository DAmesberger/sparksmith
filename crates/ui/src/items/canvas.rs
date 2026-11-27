//! `canvas`: a live view of what the handle at `at` names (a draft's
//! footprint), drawn by the app's own renderer at the view the person
//! navigates ([`super::Host::canvas`]): the wheel or a pinch zooms about the
//! pointer, a drag with the secondary or middle button pans (the primary
//! one too while the canvas takes no pointer), `+` and `-` zoom, the
//! arrows pan and `0` fits it again. The [`sparksmith_items::Drawing`] at
//! `overlay_at`, in the design's nanometres, is drawn over it by the
//! drawing's painter. With `select` a click picks the object under it (with
//! `many`, Shift adds or removes one); with `pointer` every primary press,
//! drag and release reaches the plugin with the point in nanometres and the
//! objects under it.
use super::{Draw, read, shown};
use crate::theme::Tokens;
use egui::{Pos2, Sense, Ui, pos2, vec2};
use serde_json::Value;
use sparksmith_items::{ItemAnswer, Phase, Pointer, Select};

/// The canvas's height, in points.
const HEIGHT: f32 = 320.0;
/// What one `+`, `-` or wheel notch zooms.
const ZOOM_STEP: f32 = 1.25;
/// What one arrow press pans, as a part of the canvas's width.
const PAN_STEP: f32 = 0.1;

pub(super) struct Spec<'a> {
    pub id: &'a str,
    pub at: &'a str,
    pub overlay_at: Option<&'a str>,
    pub select: Select,
    pub pointer: bool,
}

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, spec: &Spec<'_>, data: &Value, suffix: &str) {
    let t = Tokens::get();
    let part = format!("{}{suffix}", spec.id);
    let handle = shown(read(data, spec.at));
    let live = draw.live();
    let height = super::room(ui, draw.item.large, HEIGHT);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
    super::hold_arrows(ui, &response);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, t.radius_md, t.control_fill);
    let view = draw.state.views.get(&part).copied();
    let Some(scene) = draw.host.canvas(&painter, rect, &handle, view) else {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, false, "Canvas: not shown here"));
        crate::chat_cards::note(ui, "The canvas is not shown here");
        return;
    };
    let view = scene.view;
    let centre = rect.center();
    let to_screen = |x: f64, y: f64| -> Pos2 {
        pos2(centre.x + ((x - view.centre[0]) * f64::from(view.scale)) as f32, centre.y - ((y - view.centre[1]) * f64::from(view.scale)) as f32)
    };
    let design = |p: Pos2| -> [f64; 2] {
        let s = f64::from(view.scale.max(f32::MIN_POSITIVE));
        [view.centre[0] + f64::from(p.x - centre.x) / s, view.centre[1] - f64::from(p.y - centre.y) / s]
    };
    let to_design = |p: Pos2| -> [i64; 2] { design(p).map(|v| v.round() as i64) };
    // The plugin's marks over it, in nanometres.
    if let Some(at) = spec.overlay_at
        && let Ok(overlay) = serde_json::from_value::<sparksmith_items::Drawing>(read(data, at).clone())
        && overlay.check().is_ok()
    {
        for shape in &overlay.shapes {
            super::drawing::paint_shape(&painter, shape, &to_screen, f64::from(view.scale), false);
        }
    }
    let chosen: Vec<String> = draw.state.answer.chosen.get(&part).cloned().unwrap_or_default();
    for object in scene.objects.iter().filter(|o| chosen.contains(&o.id)) {
        painter.rect_stroke(object.rect.expand(2.0), 2.0, egui::Stroke::new(2.0, t.form_primary), egui::StrokeKind::Outside);
    }
    if response.has_focus() {
        painter.rect_stroke(rect, t.radius_md, egui::Stroke::new(2.0, t.form_primary), egui::StrokeKind::Inside);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, live, format!("Canvas of {}, {} objects", scene.name, scene.objects.len())));
    // Each object, for AccessKit and the keyboard-less pick.
    let hits = |p: Pos2| -> Vec<String> {
        let mut under: Vec<&super::CanvasObject> = scene.objects.iter().filter(|o| o.rect.expand(1.0).contains(p)).collect();
        under.sort_by(|a, b| a.rect.area().total_cmp(&b.rect.area()));
        under.into_iter().map(|o| o.id.clone()).collect()
    };
    for (index, object) in scene.objects.iter().enumerate() {
        let target = ui.interact(object.rect.intersect(rect), ui.make_persistent_id((&part, "object", index)), Sense::hover());
        let selected = chosen.contains(&object.id);
        target.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, live, selected, &object.name));
    }
    // Navigation: wheel and pinch zoom about the pointer; a drag pans.
    let mut next = view;
    if let Some(pointer) = response.hover_pos() {
        let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
        let factor = zoom * ZOOM_STEP.powf(scroll.y / 50.0);
        if (factor - 1.0).abs() > f32::EPSILON {
            let before = design(pointer);
            next.scale = (view.scale * factor).max(f32::MIN_POSITIVE);
            let s = f64::from(next.scale);
            next.centre = [before[0] - f64::from(pointer.x - centre.x) / s, before[1] + f64::from(pointer.y - centre.y) / s];
        }
    }
    let pans = |button| response.dragged_by(button);
    if pans(egui::PointerButton::Secondary) || pans(egui::PointerButton::Middle) || (!spec.pointer && pans(egui::PointerButton::Primary)) {
        let d = response.drag_delta();
        let s = f64::from(view.scale.max(f32::MIN_POSITIVE));
        next.centre = [next.centre[0] - f64::from(d.x) / s, next.centre[1] + f64::from(d.y) / s];
    }
    let mut fit = false;
    if response.has_focus() {
        ui.input(|i| {
            let step = f64::from(rect.width() * PAN_STEP) / f64::from(view.scale.max(f32::MIN_POSITIVE));
            if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                next.scale *= ZOOM_STEP;
            }
            if i.key_pressed(egui::Key::Minus) {
                next.scale /= ZOOM_STEP;
            }
            for (key, dx, dy) in [
                (egui::Key::ArrowLeft, -1.0, 0.0),
                (egui::Key::ArrowRight, 1.0, 0.0),
                (egui::Key::ArrowUp, 0.0, 1.0),
                (egui::Key::ArrowDown, 0.0, -1.0),
            ] {
                if i.key_pressed(key) {
                    next.centre = [next.centre[0] + dx * step, next.centre[1] + dy * step];
                }
            }
            fit = i.key_pressed(egui::Key::Num0);
        });
    }
    if fit {
        draw.state.views.remove(&part);
    } else if next != view || draw.state.views.contains_key(&part) {
        draw.state.views.insert(part.clone(), next);
    }
    if response.clicked() || response.drag_started() || response.is_pointer_button_down_on() {
        response.request_focus();
    }
    if !live {
        return;
    }
    let modifiers = ui.input(|i| i.modifiers);
    // A pick: the smallest object under a click.
    if spec.select != Select::None
        && response.clicked()
        && let Some(p) = response.interact_pointer_pos()
    {
        let under = hits(p);
        let mut picked = match (spec.select, modifiers.shift) {
            (Select::Many, true) => chosen.clone(),
            _ => Vec::new(),
        };
        if let Some(first) = under.first() {
            match picked.iter().position(|c| c == first) {
                Some(at) => {
                    picked.remove(at);
                }
                None => picked.push(first.clone()),
            }
        }
        if picked != chosen {
            let mut change = ItemAnswer::default();
            change.chosen.insert(part.clone(), picked);
            draw.change(&part, change);
        }
    }
    // The pointer, for a plugin that draws with it.
    if spec.pointer {
        let primary = |phase| response.interact_pointer_pos().map(|p| (phase, p));
        let event = if response.drag_started_by(egui::PointerButton::Primary) {
            // Where the button went down, not where the drag was noticed.
            ui.input(|i| i.pointer.press_origin()).map(|p| (Phase::Press, p))
        } else if response.drag_stopped_by(egui::PointerButton::Primary) {
            ui.input(|i| i.pointer.latest_pos()).map(|p| (Phase::Release, p))
        } else if response.dragged_by(egui::PointerButton::Primary) && response.drag_delta() != egui::Vec2::ZERO {
            primary(Phase::Drag)
        } else {
            None
        };
        if let Some((phase, p)) = event {
            let mut keys = Vec::new();
            for (held, name) in [(modifiers.shift, "shift"), (modifiers.alt, "alt"), (modifiers.command, "command")] {
                if held {
                    keys.push(name.to_owned());
                }
            }
            let change =
                ItemAnswer { pointer: Some(Pointer { part: part.clone(), phase, at: to_design(p), hit: hits(p), keys }), ..Default::default() };
            draw.change(&part, change);
        }
    }
}
