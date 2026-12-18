//! Sparksmith desktop editor (formerly Pcbcraft).
// Started by a click, it opens no console window beside its own.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
mod about;
mod app;
mod assembly_ui;
mod assistant;
mod autoroute_worker;
mod block_blueprint_ui;
mod build_info;
#[cfg(test)]
mod bundle_tests;
mod collab_ui;
mod commands;
mod context_menu;
mod document_version;
mod engine_worker;
mod fab_suggestions;
mod feedback_ui;
mod file_picker;
mod file_ui;
mod fill_worker;
mod generator_form;
mod generator_gallery;
mod generators;
mod gpu_compute;
mod hardware_diff_ui;
mod input_steps;
mod issue_reports;
mod issues;
mod items_host;
mod keymap;
mod keys;
mod kit;
mod layer_view;
mod library_sources;
mod lighting;
mod menu_bar;
mod model_export;
mod model_library;
mod model_scene;
#[cfg(target_os = "macos")]
mod native_menu;
mod navigation;
mod online_library;
mod online_window;
mod open_documents;
mod palette;
mod part_chooser;
mod part_editor;
mod studio_render_export;
mod system_quit;
// Wired into the Place palette by the registry slice.
mod part_issue_modal;
mod part_preview;
mod pcb_editor;
mod pcb_renderer;
mod pdn_heatmap;
mod pin_mux;
mod place_palette;
mod program_hub_ui;
mod recent_projects;
mod refusal;
mod reproducer_ui;
mod resolve_parts;
mod reveal;
mod review_pins_ui;
mod run_blocks;
mod scene;
mod schematic_editor;
mod shell;
mod sketch_glyphs;
mod spot_tool;
mod symbol_view;
#[cfg(test)]
mod test_frame;
mod ties;
mod update_preview;
mod updater;
mod variants;
mod viewport;
mod workflow_cards;

/// Tests: the fixture context (the repository's standards and materials)
/// made current on this test's thread for the rest of the test, as the
/// app makes the shipped one current on its window's thread; and its
/// material library.
#[cfg(test)]
pub(crate) fn test_materials()
-> Result<&'static sparksmith_core::materials::MaterialLibrary, String> {
    let context =
        sparksmith_core::library::standards::Context::fixture().map_err(|e| e.to_string())?;
    std::mem::forget(context.enter());
    context.materials().map_err(|e| e.to_string())
}

/// Tests: the stack of the default stackup with the material library
/// loaded.
#[cfg(test)]
pub(crate) fn test_stack() -> Result<sparksmith_solidcraft::stack::Stack, String> {
    test_materials()?;
    sparksmith_solidcraft::stack::Stack::standard().map_err(|e| e.to_string())
}

const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/sparksmith-icon.png");

pub(crate) fn window_icon() -> Option<egui::IconData> {
    let rgba = image::load_from_memory_with_format(WINDOW_ICON_PNG, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    if std::env::args().nth(1).is_some_and(|a| a == "--version") {
        println!(
            "{} {}",
            sparksmith_core::product::NAME,
            crate::build_info::version()
        );
        return Ok(());
    }
    let compact = std::env::args().any(|argument| argument == "--compact");
    app::deep_link::enqueue_args(std::env::args().skip(1));
    // Files opened from Finder arrive as AppKit events, not arguments.
    #[cfg(target_os = "macos")]
    open_documents::install();
    // So is a quit from the Dock, a logout or a shutdown: it asks about
    // unsaved work as ⌘Q does.
    #[cfg(target_os = "macos")]
    system_quit::install();
    let capture_size = app::capture::requested_window_size();
    let mut viewport = egui::ViewportBuilder::default()
        // The menu entry's name (packaging/linux), so its icon is the window's.
        .with_app_id(sparksmith_core::product::BUNDLE_ID)
        .with_inner_size(if let Some(size) = capture_size {
            size
        } else if compact {
            [900.0, 680.0]
        } else {
            [1380.0, 900.0]
        })
        .with_min_inner_size([760.0, 560.0])
        .with_title_shown(false)
        .with_titlebar_shown(false)
        .with_fullsize_content_view(true);
    if capture_size.is_some() {
        viewport = viewport
            .with_position([0.0, 0.0])
            .with_decorations(false)
            .with_resizable(false);
    }
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    // As the window was left: full screen, maximized or its frame.
    let kept = (!compact && capture_size.is_none())
        .then(app::window_state::kept)
        .flatten();
    let options = eframe::NativeOptions {
        viewport: app::window_state::restore(viewport, kept),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native(
        sparksmith_core::product::NAME,
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)?))),
    )
}
