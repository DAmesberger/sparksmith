//! A plugin run in the whole app's chat (slice E4), driven through its
//! accessibility tree on a scripted model: the test plugin's module (the
//! step fixture) on the window's session. The run is one block, open while
//! it goes; its generator choice is the options item, answered in the
//! larger pane and shown answered in the chat; the finished block folds to
//! the plugin's summary with Undo run and opens to every step; and the run
//! draws again from its folder alone after the plugin is gone.
use super::super::ax_harness::{Ax, Fallible};
use super::tests::{LARGE, SMALL, answer, app, text, wait};
use crate::run_blocks::RunBlock;
use crate::shell::Workspace;
use egui::accesskit::Role;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sparksmith_assist::fixtures;
use sparksmith_assist::workflow::{HostCatalog, load};
use std::path::{Path, PathBuf};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The step fixture as a plugin in `dir/step-fixture`: the shipped
/// datasheet workflow's manifest with its steps taken out and the
/// fixture's module, inputs, decision kinds and harness put in (as the
/// engine's own tests make it, `crates/assist/src/tests/plugin_run.rs`).
pub(super) fn plugin(dir: &Path) -> Fallible<PathBuf> {
    let root = repository();
    let module = std::fs::read(root.join("crates/step-fixture/module/step-fixture.wasm"))?;
    let sha256: String = Sha256::digest(&module)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let folder = dir.join("step-fixture");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(
        root.join("crates/automation/tests/fixtures/workflows/test-step-runner/workflow.json"),
    )?)?;
    for field in ["steps", "outputs", "harness_profile"] {
        if let Some(map) = manifest.as_object_mut() {
            map.remove(field);
        }
    }
    manifest["id"] = json!("step-fixture");
    manifest["title"] = json!("Step fixture");
    manifest["module"] = json!({"file": "step-fixture.wasm", "sha256": sha256});
    manifest["reach"]["project"] = json!("edit");
    manifest["inputs"]["terminals"] = json!({"type": "integer", "title": "Terminals"});
    for name in ["check", "apply"] {
        manifest["inputs"][name] =
            json!({"type": "text", "title": name, "optional": true, "max": 64});
    }
    manifest["decisions"] = json!([
        {"kind": "pin.table", "title": "The pin table",
         "verifiers": ["terminal-count", "pinout-preview"]},
        {"kind": "package.generator", "title": "The generator"}]);
    manifest["harnesses"] = json!(["any"]);
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("workflow.json"), manifest.to_string())?;
    std::fs::write(
        folder.join("method.md"),
        "# Step fixture\n\nA toy part design.\n",
    )?;
    std::fs::write(folder.join("step-fixture.wasm"), module)?;
    let harness = folder.join("harnesses/any");
    std::fs::create_dir_all(harness.join("prompts"))?;
    std::fs::create_dir_all(harness.join("schemas"))?;
    std::fs::write(
        harness.join("harness.json"),
        json!({"format": 1, "name": "any", "title": "Any model", "models": ["scripted"],
            "tools": [],
            "loop": {"surface_view": {"strategy": "input", "full_on_request": true},
                "reply_shape": {"strategy": "shorten", "reply_chars": 12000},
                "condense": {"strategy": "stubs-then-summary", "keep_rounds": 2,
                    "bulky_chars": 1500, "batch_chars": 12000, "trigger": 0.7,
                    "target": 0.35, "window_tokens": 80000},
                "nudge": {"after_tokens": 250000}, "recover": {"repeat_limit": 3}}})
        .to_string(),
    )?;
    std::fs::write(
        harness.join("policies.json"),
        json!({"format": 1, "decisions": {"pin.table": {
            "methods": [{"model": {"prompt": "pin-table", "schema": "pin-table"}}, "person"],
            "pass": ["terminal-count", "pinout-preview"], "attempts": 3}}})
        .to_string(),
    )?;
    std::fs::write(
        harness.join("prompts/pin-table.md"),
        "Count the pins of {{part}} ({{terminals}} terminals).\n{{fields}}\n",
    )?;
    std::fs::write(
        harness.join("schemas/pin-table.json"),
        json!({"fields": {"count": {"type": "integer", "help": "The pins the table has"}}})
            .to_string(),
    )?;
    std::fs::write(harness.join("system.md"), "You read datasheets.")?;
    Ok(folder)
}

/// The app at `window` with the plugin listed, its chat on a model that
/// counts the pins right; the run started with EXR-22's datasheet.
fn started(window: egui::Vec2) -> Fallible<(Ax, PathBuf)> {
    let mut ax = app(
        window,
        vec![
            answer("pin-table", json!({"count": 5})),
            text("The part is made."),
        ],
    )?;
    let plugins = ax.dir.path().join("plugins");
    let folder = plugin(&plugins)?;
    let conversation = ax.dir.path().join("conversation");
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        load::list(Some(&plugins), None, &HostCatalog),
        Some(conversation),
    );
    let pdf = ax.dir.path().join("exr22.pdf");
    fixtures::exr22_datasheet(&pdf)?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("EXR-22"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert("check".into(), json!("project.bom"));
    inputs.insert("apply".into(), json!("project.rename"));
    ax.app.assistant.open = true;
    let ctx = ax.ctx.clone();
    ax.app.start_run(&ctx, "step-fixture", inputs);
    Ok((ax, folder))
}

const QUESTION: &str = "Which generator makes the package of EXR-22?";

/// The block's one key.
fn block_key(ax: &Ax) -> Option<u64> {
    ax.app
        .assistant
        .conversation
        .items
        .iter()
        .find_map(|item| match item {
            crate::assistant::Item::Run(key) => Some(*key),
            _ => None,
        })
}

fn block(ax: &Ax) -> Option<&RunBlock> {
    ax.app.assistant.blocks.get(block_key(ax)?)
}

#[test]
fn a_plugin_run_is_one_block_answered_in_the_larger_pane_and_folds_to_its_summary() -> Fallible {
    for size in [SMALL, LARGE] {
        let (mut ax, plugin_folder) = started(size)?;
        let name = ax.app.engine.project().name.clone();
        wait(&mut ax, "the generator choice", |ax| {
            ax.has(Role::Button, &format!("Open {QUESTION} larger"))
        })?;
        // Open while it runs: the model request with its answer, the
        // calls, the choice that waits, Stop.
        assert!(
            !ax.all_prefix(Role::DisclosureTriangle, "waits for you: ")
                .is_empty(),
            "{}",
            ax.dump()
        );
        assert!(ax.has(Role::DisclosureTriangle, "Model: pin-table: answered"));
        assert!(ax.has(Role::DisclosureTriangle, "Read bill of materials: done"));
        assert!(ax.has(Role::Button, "Stop Step fixture"));
        assert!(ax.has(Role::Button, "Choose"));
        // A harness lists the model: no word of tuning.
        assert!(ax.all_prefix(Role::Label, "Not tuned").is_empty());
        // The chat's meter (drawn while the chat runs) counts the run's model
        // request: the scripted reply's 2,000 prompt and 300 output tokens.
        let usage = &ax.app.assistant.conversation.usage;
        assert_eq!((usage.requests, usage.tokens), (1, 2_300), "{usage:?}");

        // Larger: the same item over the canvas; the chat says where it is.
        ax.chat_button(&format!("Open {QUESTION} larger"))?;
        ax.settle();
        assert!(ax.has(Role::Button, &format!("Put {QUESTION} back in the chat")));
        assert!(ax.has(Role::Label, &format!("{QUESTION} is open larger")));
        assert_eq!(
            ax.all(Role::Button, "Choose").len(),
            1,
            "drawn in one place"
        );
        // Esc puts it back in the chat, as it closes the other panes;
        // Larger opens it again.
        ax.key(egui::Key::Escape);
        ax.settle();
        assert!(
            ax.app.assistant.blocks.larger.is_none(),
            "Esc: back in the chat"
        );
        ax.chat_button(&format!("Open {QUESTION} larger"))?;
        ax.settle();
        // The second generator, chosen there.
        ax.click(Role::RadioButton, "Gull-wing (SOIC, SOP)")?;
        ax.settle();
        ax.button("Choose")?;

        // Answered in the window is answered in the chat; the run goes on
        // to make the part and ends.
        wait(&mut ax, "the run's end", |ax| {
            ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
        })?;
        ax.settle();
        assert!(ax.app.assistant.blocks.larger.is_none(), "back in the chat");
        let summary = block(&ax)
            .and_then(|b| b.summary())
            .unwrap_or_default()
            .to_owned();
        assert!(!summary.is_empty());
        // Folded to the summary, with Undo run.
        assert!(
            !ax.all_prefix(Role::DisclosureTriangle, &format!("{summary}: "))
                .is_empty()
                && !ax.has(Role::DisclosureTriangle, "Renamed project: done"),
            "{}",
            ax.dump()
        );
        assert!(!ax.has(Role::Button, "Choose"));
        // Undo run takes back every undo step of the run.
        let labels = block(&ax).map(|b| b.labels.clone()).unwrap_or_default();
        assert_eq!(
            ax.app.engine.undo_step().map(|s| s.line()).as_deref(),
            Some("Part design: EXR-22")
        );
        ax.button("Undo run")?;
        ax.settle();
        let top = ax.app.engine.undo_step().map(|s| s.line());
        assert!(
            top.as_ref().is_none_or(|top| !labels.contains(top)),
            "{top:?}"
        );
        assert_eq!(ax.app.engine.project().name, name, "the rename undone");
        assert!(!ax.has(Role::Button, "Undo run"));
        // The run's model use counts in the conversation's.
        let spent = &ax.app.assistant.conversation.spent;
        assert_eq!((spent.input_tokens, spent.output_tokens), (2_000, 300));
        // The model is told the run ended, with its summary.
        assert!(
            ax.app.assistant.notes.iter().any(|n| n.contains(&summary)),
            "{:?}",
            ax.app.assistant.notes
        );

        // Opened, every step again; the choice read-only with its answer.
        let row = ax
            .find_prefix(Role::DisclosureTriangle, &format!("{summary}: "))?
            .name;
        ax.click(Role::DisclosureTriangle, &row)?;
        ax.settle();
        assert!(ax.has(Role::DisclosureTriangle, "Model: pin-table: answered"));
        assert!(ax.has(Role::DisclosureTriangle, "Renamed project: done"));
        assert!(
            ax.has(Role::Label, "Chosen: Gull-wing (SOIC, SOP)"),
            "{}",
            ax.dump()
        );
        assert!(
            ax.has(Role::Label, "p. 1"),
            "datasheet page citation must remain visible"
        );
        assert!(!ax.has(Role::Button, "Choose"));
        // A call opens to its Details section with raw command ID, input and reply.
        // Below the transcript's view: scrolled to, as a person does.
        ax.chat_click(Role::DisclosureTriangle, "Renamed project: done")?;
        ax.settle();
        assert!(
            ax.has(Role::Label, "Command: project.rename")
                && ax.has(Role::Label, "Input")
                && ax.has(Role::Label, "Reply"),
            "{}",
            ax.dump()
        );

        // The run draws again from its folder alone, the plugin gone.
        std::fs::remove_dir_all(&plugin_folder)?;
        let kept = block(&ax)
            .and_then(|b| b.folder.clone())
            .ok_or("the run was kept")?;
        // Kept in the app's own folder, never the project's: the record
        // holds the model's replies.
        assert!(
            kept.starts_with(ax.dir.path().join("data").join("runs")),
            "{kept:?}"
        );
        let again = RunBlock::from_folder(&kept)?;
        assert_eq!(again.summary(), Some(summary.as_str()));
        assert_eq!(
            again.item_ids(),
            block(&ax).map(RunBlock::item_ids).unwrap_or_default()
        );
        let key = ax.app.assistant.blocks.add(again);
        ax.app
            .assistant
            .conversation
            .items
            .push(crate::assistant::Item::Run(key));
        ax.settle();
        // The block read back is folded; the one opened above stays open.
        assert_eq!(
            ax.all_prefix(Role::DisclosureTriangle, &format!("{summary}: "))
                .len(),
            2
        );
        assert_eq!(
            ax.all(Role::DisclosureTriangle, "Renamed project: done")
                .len(),
            1
        );
    }
    Ok(())
}

#[test]
fn stop_ends_the_run_and_its_items_say_so() -> Fallible {
    let (mut ax, _) = started(LARGE)?;
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    ax.button("Stop Step fixture")?;
    wait(&mut ax, "the run's end", |ax| {
        ax.app.assistant.run.is_none()
    })?;
    ax.settle();
    let line = block(&ax).map(|b| b.line()).unwrap_or_default();
    let row = ax
        .find_prefix(Role::DisclosureTriangle, &format!("{line}: "))?
        .name;
    ax.click(Role::DisclosureTriangle, &row)?;
    ax.settle();
    assert!(!ax.has(Role::Button, "Choose"));
    assert!(ax.has(Role::Label, "This run was stopped"), "{}", ax.dump());
    Ok(())
}

/// A run whose call meets the window's open recovery question waits: its
/// step and the chat say so, from the run's state, and once the question is
/// answered the call goes through by itself and the run ends as it would
/// have; the plugin never hears the window was busy.
#[test]
fn a_run_waits_for_the_window_s_question_and_goes_on_once_it_is_answered() -> Fallible {
    let (mut ax, _) = started(LARGE)?;
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    // The window asks its own question, then the person answers the run's:
    // its next call (the rename) is refused as busy, and the run waits.
    ax.app.files.set_recovery_question(true);
    ax.button("Choose")?;
    wait(&mut ax, "the wait for the window", |ax| {
        block(ax).is_some_and(|b| b.window.is_some())
    })?;
    ax.settle();
    assert_eq!(
        block(&ax).map(RunBlock::line).as_deref(),
        Some("waiting for you to answer the window's question")
    );
    assert!(
        ax.has(
            Role::Label,
            "Waiting for you to answer the window's question"
        ),
        "{}",
        ax.dump()
    );
    assert!(
        !ax.all(
            Role::DisclosureTriangle,
            "Renaming project: waiting for the window: A file operation or file question is open in the window"
        )
        .is_empty(),
        "{}",
        ax.dump()
    );
    assert!(ax.app.assistant.run.is_some(), "still running");
    // Answered: the run goes on by itself and ends made.
    ax.app.files.set_recovery_question(false);
    wait(&mut ax, "the run's end", |ax| {
        ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
    })?;
    ax.settle();
    let block = block(&ax).ok_or("no block")?;
    assert!(block.window.is_none());
    assert!(
        block
            .summary()
            .is_some_and(|s| !s.is_empty() && !s.contains("busy")),
        "{:?}",
        block.summary()
    );
    assert_eq!(
        ax.app.engine.undo_step().map(|s| s.line()).as_deref(),
        Some("Part design: EXR-22")
    );
    Ok(())
}

/// ⌘P and the plugin's title, or "Assistant:" and the start of it, then
/// Enter: the plugin's entry is the palette's first row, so Enter shows
/// its card, above commands that match the query worse ("Junction point",
/// "Connect AI assistants").
#[test]
fn the_palette_ranks_a_plugin_named_by_the_query_first() -> Fallible {
    let workspaces = [Workspace::Part, Workspace::Schematic, Workspace::Pcb];
    for (workspace, query) in workspaces
        .into_iter()
        .flat_map(|w| [(w, "Step fixture"), (w, "Assistant: Step")])
    {
        let mut ax = app(LARGE, vec![])?;
        ax.app.workspace = workspace;
        ax.app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        let plugins = ax.dir.path().join("plugins");
        plugin(&plugins)?;
        ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
            load::list(Some(&plugins), None, &HostCatalog),
            None,
        );
        ax.app.palette.open();
        ax.settle();
        ax.type_text(query);
        // The help search ranks the commands off the window thread.
        for _ in 0..500 {
            ax.settle();
            if ax.app.help.commands(&ax.app.engine, query).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ax.app.help.commands(&ax.app.engine, query).is_some());
        ax.settle();
        ax.find(Role::Label, "Assistant: Step fixture")?;
        ax.key(egui::Key::Enter);
        assert_eq!(
            ax.app.workflow_cards.offers(),
            1,
            "{workspace:?} {query}: {}",
            ax.dump()
        );
        assert!(!ax.app.palette.is_open());
    }
    Ok(())
}

/// A wait is for its condition, not a time: one that a run cannot bring
/// any more (the run was stopped) gives up as soon as the run has ended,
/// naming what it waited for, long before the bound for a hung test.
#[test]
fn a_wait_the_ended_run_cannot_meet_gives_up_naming_it() -> Fallible {
    let (mut ax, _) = started(LARGE)?;
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    ax.button("Stop Step fixture")?;
    let started = std::time::Instant::now();
    let Err(why) = ax.until("a card the stopped run never shows", |ax| {
        ax.has(Role::Button, "Apply the drawing's values")
    }) else {
        return Err("a stopped run met the condition".into());
    };
    let why = why.to_string();
    assert!(
        why.starts_with(
            "a card the stopped run never shows did not happen: the run ended without it"
        ),
        "{why}"
    );
    assert!(
        started.elapsed() < super::super::ax_harness::PATIENCE / 4,
        "it gave up at the run's end, not at the bound"
    );
    Ok(())
}
