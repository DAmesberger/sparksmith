//! `image`: a picture the host holds, by what is at `at`: a handle the
//! host issued (an attached file, a rendering, `blob:41`), drawn from the
//! host's texture ([`super::Host::image`]), or an evidence object, whose
//! page the host renders ([`super::Host::page`]). Fitted to the width, never
//! enlarged. Still: it takes no answer.
use super::{evidence_line, read, shown};
use egui::Ui;
use serde_json::Value;

/// The tallest picture, in points.
const MAX_HEIGHT: f32 = 480.0;

pub(super) fn show(ui: &mut Ui, host: &dyn super::Host, at: &str, data: &Value, large: bool) {
    let value = read(data, at);
    let picture = match value {
        Value::Object(_) => host.page(ui, value).map(|(texture, size)| (texture, size, evidence_line(value))),
        other => host.image(ui, &shown(other)),
    };
    let Some((texture, size, name)) = picture else {
        crate::chat_cards::note(ui, "The picture is not shown here");
        return;
    };
    let scale = (ui.available_width() / size.x.max(1.0)).min(super::room(ui, large, MAX_HEIGHT) / size.y.max(1.0)).min(1.0);
    ui.add(egui::Image::new((texture, size * scale)).alt_text(name));
}
