//! `preview3d`: a draft's 3D model by the handle at `at`, turning, drawn
//! by the app's own part preview (its worker evaluates the body and the
//! pane shows the turning render with the footprint and symbol under it,
//! [`super::Host::preview3d`]). Still: it takes no answer. Reduced motion
//! holds the body still.
use super::{read, shown};
use egui::{Ui, vec2};
use serde_json::Value;

/// The tallest preview, in points.
const MAX_HEIGHT: f32 = 320.0;

pub(super) fn show(ui: &mut Ui, host: &dyn super::Host, at: &str, data: &Value, large: bool) {
    let handle = shown(read(data, at));
    let width = ui.available_width();
    let size = vec2(width, (width * 0.8).min(super::room(ui, large, MAX_HEIGHT)));
    match host.preview3d(ui, size, &handle) {
        Some((response, name)) => {
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, format!("3D preview of {name}")));
        }
        None => {
            crate::chat_cards::note(ui, "The 3D preview is not shown here");
        }
    }
}
