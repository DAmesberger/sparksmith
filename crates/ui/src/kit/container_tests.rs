use super::*;

/// The stored width of a resizable right dock, default 360 and largest 560, after a few
/// frames of `row` in it.
fn dock_width(row: impl Fn(&mut egui::Ui)) -> f32 {
    let ctx = Context::default();
    crate::fonts::setup_bundled_fonts(&ctx);
    let mut width = 0.0;
    for _ in 0..3 {
        let input =
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 900.0))), ..Default::default() };
        let mut out = ctx.run_ui(input, |ui| {
            let host = Container::new(ui.ctx(), Surface::Panel);
            let panel = host.edge("dock", Edge::Right).resizable(true).default_size(360.0).size_range(300.0..=560.0);
            let frame = Frame::new().inner_margin(egui::Margin::same(8));
            width = host.show_edge(ui, panel, frame, |ui| row(ui)).response.rect.width();
        });
        // Nothing is painted here.
        out.textures_delta.clear();
    }
    width
}

/// A row wider than a side dock neither widens it nor stops wrapping text from
/// wrapping at its edge.
#[test]
fn a_side_dock_keeps_its_width_whatever_its_content() {
    assert_eq!(
        dock_width(|ui| {
            ui.label("short");
        }),
        360.0
    );
    // A row that cannot wrap: it is clipped at the dock's edge.
    assert_eq!(
        dock_width(|ui| {
            ui.allocate_exact_size(egui::vec2(800.0, 20.0), egui::Sense::hover());
        }),
        360.0
    );
    let long = "words that wrap ".repeat(40);
    assert_eq!(
        dock_width(|ui| {
            let wrapped = ui.horizontal_wrapped(|ui| ui.label(&long)).response.rect;
            assert!(wrapped.width() <= 360.0 - 16.0 + 0.5, "{wrapped:?}");
        }),
        360.0
    );
}
