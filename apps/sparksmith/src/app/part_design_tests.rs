//! Milestone 1 in the whole app: the part-design plugin
//! (`plugins/part-design`, its committed module and bundle as they are)
//! run in the window's chat on a datasheet, with a scripted model. Several
//! presets carry the package's code, so the generator choice waits as the
//! options item; the model reads a wrong pitch off the land pattern, so the
//! made lands differ and the lands item waits with the cited page beside
//! the stated value; Apply asks the model again and makes the part again in
//! place, and the run folds to its summary. Pictures of both items in both
//! themes.
use super::super::ax_harness::{Ax, Fallible};
use super::tests::{LARGE, answer, app, text, wait};
use crate::run_blocks::RunBlock;
use egui::accesskit::Role;
use serde_json::json;
use sparksmith_assist::workflow::{HostCatalog, load};
use std::path::Path;

/// A three-page datasheet: the pin table, the drawing with the package's
/// code and its land pattern, the ordering table (as the plugin's own tests
/// write it). The drawing prints a lead width of 0.5 mm, so
/// the model's wrong pitch (it reads that width) stands on its page and
/// only the made lands give it away.
fn datasheet(dir: &Path) -> Fallible<std::path::PathBuf> {
    let path = dir.join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        sparksmith_assist::fixtures::text_pdf(&[
            &words(
                "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
                "PIN 1 IN PIN 2 GND PIN 3 EN ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(path)
}

/// The land pattern's values the model reads: six lands at `pitch` mm.
fn values(pitch: f64) -> sparksmith_assist::model::ModelReply {
    answer(
        "package-values",
        json!({"params": {}, "stated": {"count": 6, "pitch": {"value": pitch}}}),
    )
}

/// The app at 1920×1080 with the part-design plugin listed, the run
/// started on EXR-6's datasheet.
fn started() -> Fallible<Ax> {
    let mut ax = app(
        LARGE,
        vec![
            answer(
                "find-pages",
                json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
            ),
            // "SOT-23" fits several presets: the person chooses.
            answer(
                "package",
                json!({"code": "SOT-23", "terminals": 0, "pitch": "0.95mm"}),
            ),
            // A wrong pitch off the land pattern (the lead width the page
            // prints), then the right one.
            values(0.5),
            values(0.95),
            // The pin table, read right.
            answer(
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "IN", "type": "P", "functions": [{"label": "IN", "direction": "power_input"}]},
                    {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                    {"number": "3", "name": "EN", "type": "I", "functions": [{"label": "EN", "direction": "input"}]},
                    {"number": "4", "name": "NC", "type": "-", "functions": []},
                    {"number": "5", "name": "OUT", "type": "O", "functions": [{"label": "OUT", "direction": "power_output"}]},
                    {"number": "6", "name": "FB", "type": "I", "functions": [{"label": "FB", "direction": "input"}]}],
                    "peripherals": []}),
            ),
            // No page of this datasheet shows the marking.
            answer("marking-page", json!({"page": 0})),
            text("The package is made."),
        ],
    )?;
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/part-design");
    let listed: Vec<_> = load::list(Some(&plugins), None, &HostCatalog)
        .into_iter()
        .filter(|l| l.id == "part-design")
        .collect();
    assert_eq!(listed.len(), 1, "the plugin is listed");
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        listed,
        Some(ax.dir.path().join("conversation")),
    );
    let pdf = datasheet(ax.dir.path())?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("Exemplar EXR-6DBVR"));
    ax.app.assistant.open = true;
    let ctx = ax.ctx.clone();
    ax.app.start_run(&ctx, "part-design", inputs);
    Ok(ax)
}

/// What the block says of a run on the plugin's fallback harness.
const NOT_TUNED: &str = "Not tuned for your model; it runs on the harness made for Baseline";

fn block(ax: &Ax) -> Option<&RunBlock> {
    ax.app
        .assistant
        .conversation
        .items
        .iter()
        .find_map(|item| match item {
            crate::assistant::Item::Run(key) => ax.app.assistant.blocks.get(*key),
            _ => None,
        })
}

/// The run's items, each picture in both themes.
fn pictures(ax: &mut Ax, name: &str) -> Fallible {
    for (theme, word) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
        ax.theme = Some(theme);
        ax.settle();
        assert_eq!(sparksmith_ui::theme::is_dark(), theme == egui::Theme::Dark);
        ax.picture(&format!("{name}-{word}"))?;
    }
    ax.theme = None;
    ax.settle();
    Ok(())
}

#[test]
fn the_part_plugin_runs_in_the_chat_and_apply_remakes_the_lands_from_the_drawing() -> Fallible {
    let mut ax = started()?;
    // The generator choice: the standard options item, the first preset
    // recommended.
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    assert!(
        ax.all_prefix(Role::RadioButton, "").len() >= 2,
        "several presets: {}",
        ax.dump()
    );
    // No harness of the plugin lists the scripted model: it runs on the
    // baseline, and the block says so.
    assert!(ax.has(Role::Label, NOT_TUNED), "{}", ax.dump());
    pictures(&mut ax, "m1-generator-choice")?;
    ax.button("Choose")?;

    // The lands differ from the drawing: the lands item, each value beside
    // the generated one, the cited page beside the stated value.
    wait(&mut ax, "the lands item", |ax| {
        ax.has(Role::Button, "Apply the drawing's values")
    })?;
    assert!(
        ax.has(Role::Label, "Lands against the drawing"),
        "{}",
        ax.dump()
    );
    assert!(ax.has(Role::Button, "Keep the generated lands"));
    // The generated footprint is drawn beside the drawing's page, by its
    // published revision: nothing is drafted yet.
    assert!(
        !ax.all_prefix(Role::Image, "Preview of ").is_empty(),
        "{}",
        ax.dump()
    );
    for shown in ["Pitch", "0.5 mm", "0.95 mm"] {
        assert!(
            ax.texts.iter().any(|t| t.contains(shown)),
            "{shown}: {:?}",
            ax.texts
        );
    }
    // The page the excerpt cites is the run's datasheet's, rendered.
    wait(&mut ax, "the cited page", |ax| {
        block(ax).is_some_and(|b| b.pages.ready() == 1)
    })?;
    pictures(&mut ax, "m1-lands")?;

    // Apply: the model is asked again, the part made again in place, and
    // the run folds to its summary with Undo run.
    ax.button("Apply the drawing's values")?;
    wait(&mut ax, "the run's end", |ax| {
        ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
    })?;
    ax.settle();
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(!summary.is_empty(), "{}", ax.dump());
    assert!(summary.contains("6 pins are read"), "{summary}");
    assert!(
        !ax.all_prefix(Role::DisclosureTriangle, &format!("{summary}: "))
            .is_empty(),
        "{}",
        ax.dump()
    );
    assert!(ax.has(Role::Button, "Undo run"), "{}", ax.dump());
    // One component made, its lands what the drawing states.
    let library = &ax.app.engine.project().library;
    assert!(!library.components.is_empty(), "the part was made");
    // Folded, the block still says so, and so does the model's note.
    assert!(ax.has(Role::Label, NOT_TUNED), "{}", ax.dump());
    assert!(
        ax.app.assistant.notes.iter().any(|n| n.contains(NOT_TUNED)),
        "{:?}",
        ax.app.assistant.notes
    );
    pictures(&mut ax, "m1-done")?;
    Ok(())
}
