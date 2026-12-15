//! The pin-mux panel in the whole app, on the shipped ESP32-S31 dev board:
//! it owns the keyboard while open, as a modal does.
use super::ax_harness::{Ax, Fallible};
use crate::shell::Workspace;
use egui::{Key, Modifiers};
use sparksmith_core::Engine;

const TITLE: &str = "U1 · Pin assignment";

/// The dev board in the Schematic workspace with U1 selected and its
/// pin-mux panel open, after one undoable edit (a rename).
fn with_the_panel_open() -> Fallible<(Ax, sparksmith_core::Id)> {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    let mut ax = Ax::with_engine(engine, Workspace::Schematic)?;
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Renamed before the panel".into(),
            },
        ),
    )?;
    let project = ax.app.engine.project().clone();
    let u1 = project.instance_by_designator("U1").ok_or("U1")?.id;
    ax.app.schematic.select_instance(Some(u1), &project);
    ax.settle();
    crate::pin_mux::reveal(&ax.ctx, u1, None);
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == TITLE),
        "the panel is open: {:?}",
        ax.texts
    );
    Ok((ax, u1))
}

fn panel_shown(ax: &Ax) -> bool {
    ax.texts.iter().any(|t| t == TITLE)
}

/// Beta.2 QA BUG-S2-06 (GUI-13 regression): while the pin-mux panel is
/// open, Ctrl+Z, Ctrl+Shift+Z, Delete and Ctrl+R never act on the document
/// under it, and Esc closes it.
#[test]
fn the_open_pin_mux_panel_owns_the_keys_and_closes_on_escape() -> Fallible {
    let (mut ax, u1) = with_the_panel_open()?;
    let revision = ax.app.engine.content_revision();
    let undo = ax.app.engine.undo_len();
    ax.command_key(Key::Z);
    ax.key_with(
        Key::Z,
        Modifiers {
            shift: true,
            ..Modifiers::COMMAND
        },
    );
    ax.key(Key::Delete);
    ax.command_key(Key::R);
    ax.settle();
    assert_eq!(
        ax.app.engine.content_revision(),
        revision,
        "nothing changed under the panel"
    );
    assert_eq!(ax.app.engine.undo_len(), undo);
    assert_eq!(ax.app.engine.project().name, "Renamed before the panel");
    assert!(
        ax.app.engine.project().instance(u1).is_some(),
        "U1 is still there"
    );
    assert!(panel_shown(&ax), "the panel stays open");

    ax.key(Key::Escape);
    ax.settle();
    assert!(!panel_shown(&ax), "Esc closes the panel");
    assert!(!crate::pin_mux::is_open(&ax.ctx, u1));
    assert_eq!(
        ax.app.engine.content_revision(),
        revision,
        "Esc changed nothing"
    );

    // With the panel closed, Ctrl+Z undoes again.
    ax.command_key(Key::Z);
    ax.settle();
    assert_ne!(ax.app.engine.project().name, "Renamed before the panel");
    Ok(())
}
