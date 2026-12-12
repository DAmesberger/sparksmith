//! Beta.2 live-QA regressions of shard 1 (global, hub, AI, settings and
//! help), driven through the accessibility tree ([`Ax`]) as the VM run
//! drove them.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::{Key, Role};

/// S1-03: File › Open Recent is a kit row with an icon like its siblings,
/// and its flyout names each project with a readable folder: a long one is
/// cut from the left ("name · …/tail"), never shown as just "name · …".
#[test]
fn open_recent_shows_readable_folders() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let folder = ax
        .dir
        .path()
        .join("projects/customer-alpha/hardware/revisions/2026/q4");
    std::fs::create_dir_all(&folder)?;
    let deep = folder.join("wave_a_all.sparksmith");
    std::fs::write(&deep, b"")?;
    ax.app.sources.remember_project(&deep);
    ax.click(Role::Button, "File")?;
    ax.settle();
    let row = ax.find(Role::Button, crate::menu_bar::RECENT_TITLE)?;
    let open = ax.find(Role::Button, "Open…")?;
    assert!(
        (row.rect.left() - open.rect.left()).abs() < 1.0
            && (row.rect.width() - open.rect.width()).abs() < 1.0,
        "Open Recent {:?} lines up with Open… {:?}",
        row.rect,
        open.rect
    );
    ax.hover(row.center());
    ax.settle();
    let entry = ax.find_prefix(Role::Button, "wave_a_all · ")?;
    let folder = entry
        .name
        .strip_prefix("wave_a_all · ")
        .ok_or("no folder")?;
    assert!(
        folder.ends_with("/q4") && folder.chars().count() > 4,
        "the folder's tail is readable: {:?}",
        entry.name
    );
    Ok(())
}

/// S1-07: F1 opens Offline Help whatever the pointer rests on: the canvas
/// of each workspace, the Browser, or the ribbon.
#[test]
fn f1_opens_help_over_every_surface() -> Fallible {
    for workspace in [Workspace::Pcb, Workspace::Schematic, Workspace::Part] {
        for at in [
            egui::pos2(700.0, 500.0),
            egui::pos2(120.0, 300.0),
            egui::pos2(300.0, 90.0),
        ] {
            let mut ax = Ax::new(workspace)?;
            ax.app
                .engine
                .set_context(sparksmith_io::standards::shipped_context()?);
            ax.click_at(at);
            ax.settle();
            ax.key(Key::F1);
            ax.settle();
            assert!(
                ax.app.help.open,
                "F1 over {at:?} on {workspace:?}: {}",
                ax.dump()
            );
        }
    }
    Ok(())
}

/// S1-17: Settings › Updates › Check now shows the Updates window (as
/// Help › Check for updates… does); it never just closes Settings.
#[test]
fn settings_check_now_shows_the_updates_window() -> Fallible {
    // As the run had it: a new project, under the welcome card.
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::with_engine(crate::file_ui::new_project()?.0, Workspace::Pcb)?;
    ax.app.welcome = Some(ax.app.engine.revision());
    ax.settle();
    assert!(
        ax.has(Role::Button, "Blank Board"),
        "the welcome card shows"
    );
    ax.app.settings_window.toggle();
    ax.settle();
    assert!(ax.app.settings_window.is_open());
    let window = ax
        .ctx
        .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
        .unwrap_or_else(|| ax.ctx.content_rect());
    for _ in 0..80 {
        let button = ax.find(Role::Button, "Check now")?;
        if window.contains_rect(button.rect) {
            break;
        }
        ax.hover(window.center());
        ax.frame(vec![egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -120.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        }]);
        ax.settle();
    }
    ax.button("Check now")?;
    ax.settle();
    // Frames later too: the window stays, and shows what the check found.
    for _ in 0..4 {
        ax.settle();
    }
    assert!(
        ax.app.updater.is_open(),
        "Check now opens Updates: {}",
        ax.dump()
    );
    assert!(
        ax.has(Role::Button, "Open the release page") || ax.has(Role::Button, "Cancel"),
        "the Updates window is drawn: {}",
        ax.dump()
    );
    // Nothing is drawn over it: the welcome card waits until it closes.
    assert!(!ax.has(Role::Button, "Blank Board"), "{}", ax.dump());
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.app.updater.is_open());
    assert!(
        ax.has(Role::Button, "Blank Board"),
        "the welcome card comes back"
    );
    Ok(())
}

/// S1-04: after a Browser row was clicked, Down and Up step to the next
/// and previous rows and select what they name; a click on the canvas
/// gives the arrows back.
#[test]
fn arrow_keys_step_through_the_browser_after_a_click() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let project = std::sync::Arc::clone(ax.app.engine.project_arc());
    let placed: Vec<(String, sparksmith_core::Id)> = project
        .instances
        .iter()
        .filter(|i| project.placement_of(i.id).is_some())
        .map(|i| (i.designator.clone(), i.id))
        .collect();
    assert!(placed.len() >= 2, "the demo has placed parts");
    let rows = |ax: &Ax| -> Fallible<Vec<(f32, sparksmith_core::Id)>> {
        let folder = ax.find(Role::Button, "Placements")?;
        let mut rows: Vec<(f32, sparksmith_core::Id)> = placed
            .iter()
            .flat_map(|(name, id)| {
                ax.all(Role::Button, name)
                    .into_iter()
                    .filter(|n| n.rect.top() > folder.rect.top() && n.rect.left() < 400.0)
                    .map(|n| (n.rect.top(), *id))
                    .collect::<Vec<_>>()
            })
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        Ok(rows)
    };
    if rows(&ax)?.is_empty() {
        ax.click(Role::Button, "Placements")?;
        ax.settle();
    }
    let shown = rows(&ax)?;
    let (Some((_, first)), Some((_, second))) = (shown.first().copied(), shown.get(1).copied())
    else {
        return Err("fewer than two placement rows".into());
    };
    let name = |id: sparksmith_core::Id| {
        placed
            .iter()
            .find(|(_, i)| *i == id)
            .map(|(n, _)| n.clone())
            .unwrap_or_default()
    };
    let first_row = ax
        .all(Role::Button, &name(first))
        .into_iter()
        .find(|n| n.rect.left() < 400.0)
        .map(|n| n.center())
        .ok_or("no first row")?;
    ax.click_at(first_row);
    ax.settle();
    assert_eq!(ax.app.pcb.selected_instance(), Some(first));
    ax.key(Key::ArrowDown);
    ax.settle();
    assert_eq!(
        ax.app.pcb.selected_instance(),
        Some(second),
        "Down selects the next row"
    );
    ax.key(Key::ArrowUp);
    ax.settle();
    assert_eq!(ax.app.pcb.selected_instance(), Some(first), "Up goes back");
    // A click elsewhere hands the arrows back: Down no longer steps.
    ax.click_at(egui::pos2(700.0, 500.0));
    ax.settle();
    let before = ax.app.pcb.selected_instance();
    ax.key(Key::ArrowDown);
    ax.settle();
    assert_eq!(ax.app.pcb.selected_instance(), before);
    Ok(())
}

/// S1-18: a profile row in Settings › AI shows all its words: the summary
/// wraps beside its action instead of ending in "…"; and the API key
/// field's hint fits the field whole.
#[test]
fn settings_rows_show_their_words_whole() -> Fallible {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    let text = "claude · built in · for claude-opus-5-5, claude-sonnet-5, claude-haiku-5";
    let mut shapes = Vec::new();
    let mut hint = "";
    for _ in 0..2 {
        let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            ui.set_width(340.0);
            crate::kit::summary_row_wrapped(ui, text, Some("Copy to edit"));
            hint = super::settings_ai::key_hint(ui, 95.0);
        });
        shapes = out.shapes;
    }
    let shown: Vec<std::sync::Arc<egui::Galley>> = shapes
        .into_iter()
        .filter_map(|c| match c.shape {
            egui::Shape::Text(t) => Some(t.galley),
            _ => None,
        })
        .collect();
    let row = shown
        .iter()
        .find(|g| g.text() == text)
        .ok_or("the profile text is not painted")?;
    assert!(!row.elided, "the profile row is cut");
    assert!(row.rows.len() > 1, "it wraps");
    assert!(shown.iter().any(|g| g.text() == "Copy to edit"));
    assert!(!hint.is_empty() && hint != "Paste your API key", "{hint}");
    Ok(())
}

/// Beta.2 QA P1-12: double-clicking the Production Path text field focuses it
/// reliably and prevents subsequent keystrokes from leaking into PCB canvas
/// hotkeys (like Board shape or Rectangle).
#[test]
fn double_clicking_production_path_focuses_and_blocks_canvas_hotkeys() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.button("Production")?;
    ax.settle();
    let path = ax.find(Role::TextInput, "Path")?;
    ax.click_at(path.center());
    ax.click_at(path.center());
    ax.frame(vec![
        egui::Event::Text("/tmp/out".into()),
        egui::Event::Key {
            key: Key::B,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::Key {
            key: Key::R,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    ax.settle();
    assert!(
        !ax.app.pcb.shape_active(),
        "typing after double-clicking Production Path must not enter Board shape mode"
    );
    Ok(())
}
