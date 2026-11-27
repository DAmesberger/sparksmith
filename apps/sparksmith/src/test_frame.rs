//! One headless egui frame for the app's tests.

/// Run one frame of `draw` on `ctx` and return its output. No renderer
/// takes the frame's texture uploads (the font atlas on the first frame, a
/// test's pictures), so they are handed over here: egui's debug assertion
/// panics when an output is dropped with them still pending.
pub(crate) fn run(
    ctx: &egui::Context,
    input: egui::RawInput,
    draw: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    run_keeping(ctx, input, draw, |_| {})
}

/// [`run`] for a test that pictures its frames: `keep` sees the uploads
/// (to keep the font atlas) before they are handed over.
pub(crate) fn run_keeping(
    ctx: &egui::Context,
    input: egui::RawInput,
    draw: impl FnMut(&mut egui::Ui),
    keep: impl FnOnce(&egui::TexturesDelta),
) -> egui::FullOutput {
    let mut out = ctx.run_ui(input, draw);
    keep(&out.textures_delta);
    out.textures_delta.clear();
    out
}
