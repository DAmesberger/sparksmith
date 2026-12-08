//! Restart now after an update goes through the window's own quit: unsaved
//! work gets the same question, Cancel keeps Sparksmith open and starts
//! nothing, Don't Save closes it and starts the new version.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::{Key, Modifiers, Role};
use sparksmith_update::install::Outcome;
use std::path::PathBuf;

const QUESTION: &str = "Save changes before quitting?";

fn installed(ax: &mut Ax) {
    ax.app.updater.installed_for_test(Outcome {
        version: "9.9.9".into(),
        program: PathBuf::from("/opt/sparksmith/bin/sparksmith-desktop"),
        old_library: PathBuf::from("/opt/.sparksmith.old/share/sparksmith/library"),
    });
}

#[test]
fn restart_asks_about_unsaved_work_and_cancel_keeps_sparksmith_open() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.click(Role::TextInput, "Title")?;
    ax.key_with(Key::A, Modifiers::COMMAND);
    ax.type_text("UNSAVED");
    ax.key(Key::Enter);
    ax.settle();
    assert!(ax.app.files.dirty(), "unsaved work");
    installed(&mut ax);
    ax.settle();
    assert!(
        ax.has(
            Role::Label,
            "Sparksmith 9.9.9 is installed. Restart to use it."
        ),
        "{}",
        ax.dump()
    );
    ax.button("Restart now")?;
    ax.until("the unsaved-work question", |ax| {
        ax.has(Role::Label, QUESTION)
    })?;
    ax.button("Cancel")?;
    ax.until("the question closed", |ax| !ax.has(Role::Label, QUESTION))?;
    ax.settle();
    assert!(!ax.app.closing, "Sparksmith stays open");
    assert!(!ax.app.updater.restarting(), "no restart");
    assert_eq!(
        ax.app.updater.take_launch(),
        None,
        "nothing starts at the next quit"
    );
    assert!(ax.app.files.dirty(), "the work is still there");

    // Restart again, and this time don't save: it closes and the new
    // version starts as it exits.
    ax.button("Restart now")?;
    ax.until("the unsaved-work question", |ax| {
        ax.has(Role::Label, QUESTION)
    })?;
    ax.button("Don't Save")?;
    ax.until("the close", |ax| ax.app.closing)?;
    assert_eq!(
        ax.app.updater.take_launch(),
        Some(PathBuf::from("/opt/sparksmith/bin/sparksmith-desktop"))
    );
    Ok(())
}

#[test]
fn escape_closes_the_updates_window() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    installed(&mut ax);
    ax.settle();
    assert!(ax.app.updater.is_open());
    assert!(ax.has(
        Role::Label,
        "Sparksmith 9.9.9 is installed. Restart to use it."
    ));
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.app.updater.is_open(), "Esc closes the Updates dialog");
    Ok(())
}
