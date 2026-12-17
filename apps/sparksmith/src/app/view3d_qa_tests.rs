//! Beta.2 live-QA shard 4 regressions in PCB 3D, through the whole app's
//! frame, headless: the Layers popover's nested dropdowns and the explode
//! control.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::accesskit::Role;

/// Scroll the Layers popover (at the 3D view's bottom left) until the
/// node of `role` named `name` lies inside it, as a person scrolls a long
/// popover; that node.
fn reveal(ax: &mut Ax, role: Role, name: &str) -> Fallible<super::ax_harness::Node> {
    let view = ax.app.scene.viewport.rect().ok_or("no 3D view")?;
    // The popover's scrollable bottom, above the sticky Export Studio Render
    // footer, hint line, and navigation bar.
    let bottom = view.bottom() - crate::kit::navigation_band() - 72.0;
    let inside = egui::pos2(view.left() + 120.0, bottom - 120.0);
    for _ in 0..60 {
        let node = ax.find(role, name)?;
        if node.rect.bottom() <= bottom && node.rect.top() >= view.top() {
            return Ok(node);
        }
        let down = node.rect.bottom() > bottom;
        ax.hover(inside);
        ax.frame(vec![egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, if down { -60.0 } else { 60.0 }),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        }]);
        ax.settle();
    }
    Err(format!("{name} never scrolled into the popover").into())
}

/// PCB 3D with its Layers popover open.
fn layers_open(engine: Engine) -> Fallible<Ax> {
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    // Tall enough that the popover shows every row without scrolling.
    ax.window = egui::vec2(1380.0, 1400.0);
    ax.button("3D")?;
    model_shown(&mut ax)?;
    ax.settle();
    ax.button("Layers")?;
    ax.settle();
    if !ax.has(Role::Label, "Mode") {
        return Err(format!("the Layers popover did not open:\n{}", ax.dump()).into());
    }
    Ok(ax)
}

/// Beta.2 QA BUG-S4-07: the PDN heatmap's Mode and Power rail controls
/// inside the 3D Layers popover switch mode and power rail directly in one
/// click without closing the popover or tripping nested popup bugs.
#[test]
fn the_pdn_dropdowns_in_the_layers_popover_choose_mode_and_rail() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = layers_open(Engine::showcase()?)?;
    let (rails, _) = crate::pdn_heatmap::filtered_power_rails(ax.app.engine.project(), false);
    let (last_rail, last_name) = rails
        .last()
        .cloned()
        .ok_or("the showcase has no power rail")?;
    if rails.len() < 2 {
        return Err("the showcase needs two power rails for this test".into());
    }

    reveal(&mut ax, Role::Label, "Mode")?;
    let mode_btn = reveal(&mut ax, Role::Button, "Voltage drop (IR)")?;
    ax.click_at(mode_btn.center());
    ax.settle();
    assert_eq!(
        ax.app.pdn_heatmap.mode(),
        crate::pdn_heatmap::PdnOverlayMode::VoltageDrop
    );
    assert!(
        ax.has(Role::Label, "Mode"),
        "choosing a mode closed the popover"
    );

    reveal(&mut ax, Role::Label, "Power rail")?;
    let rail_btn = reveal(&mut ax, Role::Button, &last_name)?;
    ax.click_at(rail_btn.center());
    ax.settle();
    assert_eq!(ax.app.pdn_heatmap.selected_rail(), Some(last_rail));
    assert!(
        ax.has(Role::Label, "Power rail"),
        "choosing a rail closed the popover"
    );

    // A click outside the popover still closes it, and Layers reopens it.
    let view = ax.app.scene.viewport.rect().ok_or("no 3D view")?;
    ax.click_at(view.right_top() + egui::vec2(-40.0, 40.0));
    ax.settle();
    assert!(
        !ax.has(Role::Label, "Power rail"),
        "a click outside left it open"
    );
    ax.button("Layers")?;
    ax.settle();
    assert!(
        ax.has(Role::Label, "Power rail"),
        "Layers did not reopen it"
    );
    Ok(())
}

/// The board's model shown in PCB 3D, waited for.
fn model_shown(ax: &mut Ax) -> Fallible {
    let shown = |ax: &Ax| {
        let key = crate::scene::ModelKey::project(Arc::clone(ax.app.engine.project_arc()));
        ax.app.scene.display(&key) == crate::scene::Display::Current
    };
    for _ in 0..24_000 {
        if shown(ax) {
            return Ok(());
        }
        ax.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Err("the board's model was never shown".into())
}

/// Beta.2 QA BUG-S4-06: PCB 3D had no explode control; the stack peeled
/// only by its checks. The Layers popover's Explode slider, dragged to its
/// end, draws the layers apart (the view's bounds grow in z) without a
/// model build or a document change, and dragged back folds them flat.
#[test]
fn the_explode_slider_spreads_the_layers_without_a_rebuild() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::with_engine(Engine::showcase()?, Workspace::Pcb)?;
    ax.window = egui::vec2(1380.0, 1400.0);
    ax.button("3D")?;
    model_shown(&mut ax)?;
    ax.settle();
    let flat = ax.app.scene.viewport.scene_bounds();
    let (requests, revision) = (ax.app.scene.requests(), ax.app.engine.revision());
    ax.button("Layers")?;
    ax.settle();
    let slider = ax.find(Role::Slider, "Explode")?;
    ax.drag(
        slider.rect.left_center() + egui::vec2(8.0, 0.0),
        slider.rect.right_center() + egui::vec2(40.0, 0.0),
    );
    ax.settle();
    let view = ax.app.scene.viewport.rect();
    assert!(
        ax.app.scene.viewport.explode() > 0.99,
        "explode {} after the drag (slider={:?}, view={:?}, open={})",
        ax.app.scene.viewport.explode(),
        slider.rect,
        view,
        ax.has(Role::Slider, "Explode"),
    );
    ax.until("the exploded view", |ax| {
        let b = ax.app.scene.viewport.scene_bounds();
        b.max.z - b.min.z > flat.max.z - flat.min.z + crate::viewport::EXPLODE_GAP_MM
    })?;
    assert_eq!(
        ax.app.scene.requests(),
        requests,
        "the explode asked for a model"
    );
    assert_eq!(
        ax.app.engine.revision(),
        revision,
        "the explode changed the document"
    );
    assert!(
        ax.has(Role::Slider, "Explode"),
        "the drag closed the popover"
    );

    let slider = ax.find(Role::Slider, "Explode")?;
    ax.drag(
        slider.rect.center(),
        slider.rect.left_center() - egui::vec2(40.0, 0.0),
    );
    ax.settle();
    assert_eq!(ax.app.scene.viewport.explode(), 0.0);
    ax.until("the flat view", |ax| {
        let b = ax.app.scene.viewport.scene_bounds();
        (b.max.z - flat.max.z).abs() < 1e-6 && (b.min.z - flat.min.z).abs() < 1e-6
    })?;
    assert_eq!(ax.app.scene.requests(), requests);
    Ok(())
}
