//! Beta.2 live-QA shard 4 regressions in PCB 3D, through the whole app's
//! frame, headless: the Layers popover's nested dropdowns and the explode
//! control.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::accesskit::Role;

/// The dropdown on the row labelled `label`.
fn combo_on(ax: &Ax, label: &str) -> Fallible<super::ax_harness::Node> {
    let caption = ax.find(Role::Label, label)?;
    ax.all_prefix(Role::ComboBox, "")
        .into_iter()
        .find(|n| (n.center().y - caption.center().y).abs() < 6.0)
        .cloned()
        .ok_or_else(|| format!("no {label} dropdown in:\n{}", ax.dump()).into())
}

/// Scroll the Layers popover (at the 3D view's bottom left) until the
/// node of `role` named `name` lies inside it, as a person scrolls a long
/// popover; that node.
fn reveal(ax: &mut Ax, role: Role, name: &str) -> Fallible<super::ax_harness::Node> {
    let view = ax.app.scene.viewport.rect().ok_or("no 3D view")?;
    // The popover's bottom, above the hint line and the navigation bar.
    let bottom = view.bottom() - crate::kit::navigation_band() - 8.0;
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

/// The dropdown on the row labelled `label`, scrolled into the popover.
fn combo_shown(ax: &mut Ax, label: &str) -> Fallible<super::ax_harness::Node> {
    reveal(ax, Role::Label, label)?;
    combo_on(ax, label)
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

/// Beta.2 QA BUG-S4-07: the PDN heatmap's Mode and Power rail dropdowns
/// inside the 3D Layers popover closed the popover when clicked (both
/// took egui's one popup slot, and a click on a dropdown's item counted
/// as outside the popover), so the rail stayed on the first one. Now a
/// mode and then a later rail are chosen and the popover stays open.
#[test]
fn the_pdn_dropdowns_in_the_layers_popover_choose_mode_and_rail() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = layers_open(Engine::showcase()?)?;
    let rails = crate::pdn_heatmap::discover_power_rails(ax.app.engine.project());
    let (last_rail, last_name) = rails
        .last()
        .cloned()
        .ok_or("the showcase has no power rail")?;
    if rails.len() < 2 {
        return Err("the showcase needs two power rails for this test".into());
    }

    let mode = combo_shown(&mut ax, "Mode")?;
    ax.click_at(mode.center());
    ax.settle();
    assert!(
        ax.has(Role::Label, "Mode"),
        "opening Mode closed the popover"
    );
    ax.button("Voltage drop (IR)")?;
    ax.settle();
    assert_eq!(
        ax.app.pdn_heatmap.mode(),
        crate::pdn_heatmap::PdnOverlayMode::VoltageDrop
    );
    assert!(
        ax.has(Role::Label, "Mode"),
        "choosing a mode closed the popover"
    );

    let rail = combo_shown(&mut ax, "Power rail")?;
    ax.click_at(rail.center());
    ax.settle();
    assert!(
        ax.has(Role::Label, "Power rail"),
        "opening Power rail closed the popover"
    );
    ax.button(&last_name)?;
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
        let key = crate::scene::ModelKey::Project(Arc::clone(ax.app.engine.project_arc()));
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
        slider.rect.left_center(),
        slider.rect.right_center() + egui::vec2(40.0, 0.0),
    );
    ax.settle();
    assert!(
        ax.app.scene.viewport.explode() > 0.99,
        "explode {} after the drag",
        ax.app.scene.viewport.explode()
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
