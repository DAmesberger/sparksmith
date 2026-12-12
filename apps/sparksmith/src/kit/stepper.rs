//! Compact controls of a generated part's form: a whole-number stepper
//! (`−`, the number, `+`), a row of quick picks beside a field, and the
//! `Auto` tag of a value the module suggests.
use super::form::{NumberInput, number_input};
use egui::{RichText, Ui};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// The value one press of `−` (`up` false) or `+` takes `value` to: the
/// next multiple of `step` from `min` in that direction, clamped into
/// `min..=max`; `None` at the end of the range. A step under 1 steps by 1.
pub fn stepped(value: i64, min: i64, max: i64, step: i64, up: bool) -> Option<i64> {
    let step = step.max(1);
    let offset = value.saturating_sub(min);
    let rem = offset.rem_euclid(step);
    let next = if up {
        value.saturating_add(step - rem)
    } else if rem == 0 {
        value.saturating_sub(step)
    } else {
        value.saturating_sub(rem)
    };
    let next = next.clamp(min, max.max(min));
    (next != value).then_some(next)
}

/// A whole-number field between `−` and `+` buttons that step by `step`
/// over `min..=max`; typing a number works as in [`number_input`].
pub fn stepper(
    ui: &mut Ui,
    id: &str,
    value: i64,
    min: i64,
    max: i64,
    step: i64,
) -> (Option<i64>, NumberInput) {
    let t = Tokens::get();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_4;
        let down = stepped(value, min, max, step, false);
        let minus = ui
            .add_enabled_ui(down.is_some(), |ui| ui_kit::button(ui, "−", Button::Small))
            .inner
            .on_hover_text(format!("Fewer (step {})", step.max(1)));
        let plus_width = t.control_height + ui.spacing().item_spacing.x;
        let mut shown = value as f64;
        let field = ui
            .allocate_ui(
                egui::vec2(
                    (ui.available_width() - plus_width).max(t.control_height),
                    t.control_height,
                ),
                |ui| number_input(ui, id, &mut shown, "", min as f64..=max as f64),
            )
            .inner;
        let up = stepped(value, min, max, step, true);
        let plus = ui
            .add_enabled_ui(up.is_some(), |ui| ui_kit::button(ui, "+", Button::Small))
            .inner
            .on_hover_text(format!("More (step {})", step.max(1)));
        let typed = field
            .changed
            .then(|| shown.round())
            .filter(|v| v.is_finite() && v.abs() < 9.0e15)
            .map(|v| v as i64)
            .filter(|v| *v != value);
        let new = if minus.clicked() {
            down
        } else if plus.clicked() {
            up
        } else {
            typed
        };
        (new, field)
    })
    .inner
}

/// Small chips, one per `(label, selected)`; the index of the one clicked.
pub fn quick_picks(ui: &mut Ui, picks: &[(String, bool)]) -> Option<usize> {
    let mut clicked = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = Tokens::get().space_4;
        for (i, (label, selected)) in picks.iter().enumerate() {
            let style = if *selected {
                Button::SmallSelected
            } else {
                Button::Small
            };
            if ui_kit::button(ui, label, style).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// The tag of a value the module suggests: a dim `Auto` while it follows
/// the values it is derived from, or a `↺ Auto` button once it was set by
/// hand. Whether that button was clicked.
pub fn auto_tag(ui: &mut Ui, pinned: bool, follows: &str) -> bool {
    let t = Tokens::get();
    if pinned {
        ui_kit::button(ui, "↺ Auto", Button::Small)
            .on_hover_text(format!("Set by hand; follow {follows} again"))
            .clicked()
    } else {
        ui.label(RichText::new("Auto").size(t.font_small).color(t.form_dim))
            .on_hover_text(format!("Follows {follows} until you set it"));
        false
    }
}
