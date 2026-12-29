//! The datasheet workflow in the whole app's chat, driven through its
//! accessibility tree on a scripted model (no network, no paid calls): a
//! message with an `@` file and the part number, or a dropped PDF, offers
//! the workflow on one compact card filled from the conversation (an inline
//! field only for the part name nothing gave), Accept and continue (Enter)
//! starts the run, the run block follows the steps with Stop, the
//! generator choice waits for Continue or Change, the pinout's impact card
//! for Apply, and the result card opens the drafts in the editor and
//! undoes the whole run as one step. Stop mid-run leaves the document as it
//! was; Just chat goes on as chat; the start page's Create from datasheet…
//! opens the chat on the card. At 1024×640 and 1920×1080.
use super::super::ax_harness::{Ax, Fallible};
use crate::assistant::State;
use crate::assistant::worker::ChatModel;
use crate::shell::Workspace;
use egui::accesskit::Role;
use serde_json::{Value, json};
use sparksmith_assist::fixtures;
use sparksmith_assist::model::{
    ModelBackend, ModelProfile, ModelReply, ModelRequest, Part, Role as Speaker, StopReason,
};
use sparksmith_assist::usage::Usage;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(super) const SMALL: egui::Vec2 = egui::vec2(1024.0, 640.0);
pub(super) const LARGE: egui::Vec2 = egui::vec2(1920.0, 1080.0);

/// A model answering from a script shared with the test.
struct Script(Arc<Mutex<VecDeque<ModelReply>>>);

impl ModelBackend for Script {
    fn label(&self) -> String {
        "script".into()
    }
    fn send(&mut self, _: &ModelRequest<'_>) -> sparksmith_assist::Result<ModelReply> {
        self.0
            .lock()
            .ok()
            .and_then(|mut replies| replies.pop_front())
            .ok_or_else(|| sparksmith_assist::Error::Protocol("the script ended".into()))
    }
    fn count_prompt_tokens(
        &mut self,
        _: &ModelRequest<'_>,
    ) -> sparksmith_assist::Result<Option<u64>> {
        Ok(None)
    }
}

fn reply(content: Vec<Part>, stop: StopReason) -> ModelReply {
    ModelReply {
        model: "scripted".into(),
        content,
        stop,
        usage: Usage {
            input_tokens: 2_000,
            output_tokens: 300,
            ..Usage::default()
        },
        usage_estimated: false,
        relay_meta: None,
    }
}

/// The model's answer to a judgement step.
pub(super) fn answer(step: &str, result: Value) -> ModelReply {
    reply(
        vec![Part::ToolCall {
            id: format!("answer-{step}"),
            name: "query".into(),
            input: json!({"name": "assist.step_result", "params": {"step": step, "result": result}}),
            malformed: None,
            replay: None,
        }],
        StopReason::ToolCalls,
    )
}

pub(super) fn text(text: &str) -> ModelReply {
    reply(vec![Part::text(text)], StopReason::EndTurn)
}

/// The three judgement steps' answers for EXR-22, then `after`.
fn script(after: Vec<ModelReply>) -> Vec<ModelReply> {
    fixtures::exr22_answers()
        .into_iter()
        .map(|(step, result)| answer(step, result))
        .chain(after)
        .collect()
}

/// The demo project on the Component workspace at `window`, its chat on
/// `replies`, with the step runner's fixture workflow
/// (`test-step-runner`) as its only workflow.
pub(super) fn app(window: egui::Vec2, replies: Vec<ModelReply>) -> Fallible<Ax> {
    let mut ax = Ax::new(Workspace::Part)?;
    ax.window = window;
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        crate::workflow_cards::tests::fixture(),
        Some(ax.dir.path().join("conversation")),
    );
    // The fixture's harness profile, as the person's own: it is not shipped.
    let harnesses = ax.dir.path().join("config").join("assist-harness");
    std::fs::create_dir_all(&harnesses)?;
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/automation/tests/fixtures/harness/datasheet.json"),
        harnesses.join("datasheet.json"),
    )?;
    let script = Arc::new(Mutex::new(VecDeque::from(replies)));
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::openai_compatible("scripted", 131_072),
        connect: Arc::new(move || {
            Ok(Box::new(Script(Arc::clone(&script))) as Box<dyn ModelBackend>)
        }),
    });
    ax.settle();
    Ok(ax)
}

/// A file dropped on the window from this computer.
#[derive(Debug)]
struct Dropped(std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// Frames until `done` ([`Ax::until`]: the condition, not a time); the
/// error shows the chat.
pub(super) fn wait(ax: &mut Ax, what: &str, done: impl FnMut(&Ax) -> bool) -> Fallible {
    ax.until(what, done)
        .map_err(|why| format!("{why}:\n{}", ax.dump()).into())
}

/// Drop EXR-22's datasheet on the window; the workflow's compact card
/// shows with the file read and an inline field for the part name only.
fn drop_datasheet(ax: &mut Ax) -> Fallible {
    let pdf = ax.dir.path().join("exr22.pdf");
    fixtures::exr22_datasheet(&pdf)?;
    ax.drop_files(vec![Arc::new(Dropped(pdf))]);
    wait(ax, "the workflow card", |ax| {
        ax.has(Role::Button, "Accept and continue")
            && !ax
                .all_prefix(Role::Button, "exr22.pdf · 2 pages")
                .is_empty()
    })?;
    ax.find(Role::Label, "Datasheet → component")?;
    ax.find(Role::TextInput, "Part name")?;
    assert!(!ax.has(Role::TextInput, "Notes"), "optional and empty");
    Ok(())
}

/// The part name in its inline field, then Enter: the run reads the
/// datasheet and plans the package, and waits on the generator choice.
fn start(ax: &mut Ax) -> Fallible {
    // The transcript scrolls the new card into view first.
    ax.settle();
    ax.click(Role::TextInput, "Part name")?;
    ax.type_text("EXR-22");
    ax.settle();
    ax.key(egui::Key::Enter);
    generator_choice(ax)
}

fn generator_choice(ax: &mut Ax) -> Fallible {
    wait(ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose another…") && ax.has(Role::Button, "Continue")
    })?;
    ax.settle();
    Ok(())
}

fn drafts(ax: &Ax) -> usize {
    ax.app.engine.drafts().items.len()
}

fn undo_line(ax: &Ax) -> Option<String> {
    ax.app.engine.undo_step().map(|s| s.line())
}

#[test]
fn a_dropped_datasheet_runs_in_the_chat_and_undoes_as_one_step() -> Fallible {
    for size in [SMALL, LARGE] {
        let mut ax = app(size, script(vec![text("I made EXR-22's drafts.")]))?;
        let before = (drafts(&ax), undo_line(&ax));
        drop_datasheet(&mut ax)?;
        start(&mut ax)?;
        // The confirmation, answered, and the run block: the workflow, its
        // steps so far and Stop.
        assert!(ax.all(Role::Label, "Datasheet → component").len() >= 2);
        assert!(ax.has(Role::Button, "Stop"));
        assert_eq!(ax.app.assistant.conversation.state, State::Waiting);
        // Nothing is made before the person lets the plan go on.
        assert_eq!(drafts(&ax), before.0);
        ax.button("Continue")?;
        wait(&mut ax, "the pinout's impact card", |ax| {
            ax.has(Role::Button, "Apply")
        })?;
        ax.settle();
        ax.button("Apply")?;
        wait(&mut ax, "the run's end", |ax| {
            ax.app.assistant.run.is_none()
        })?;
        ax.settle();
        assert_eq!(
            ax.app.assistant.conversation.state,
            State::Idle,
            "{:?}",
            ax.app.assistant.notes
        );
        // The drafts, with the pins the import brought, as one undo step.
        assert!(drafts(&ax) >= before.0 + 4, "{}", drafts(&ax));
        let made =
            sparksmith_automation::Session::lending().lend(&mut ax.app.engine, None, |session| {
                sparksmith_assist::report::drafts(&session.snapshot())
            });
        assert!(
            made.iter()
                .any(|d| d["kind"] == "component" && d["name"] == "EXR-22"),
            "{made:?}"
        );
        assert_eq!(
            undo_line(&ax).as_deref(),
            Some("Datasheet → component: EXR-22")
        );
        // The result card opens the component in the editor.
        ax.find(Role::Button, "Undo run")?;
        ax.button("Open in editor")?;
        ax.settle();
        assert_eq!(ax.app.workspace, Workspace::Part);
        assert!(ax.app.part.lineage().is_some());
        // The model is told how the run ended with the next message, and
        // goes on with it.
        assert!(
            ax.app
                .assistant
                .notes
                .iter()
                .any(|n| n.contains("ended: done")),
            "{:?}",
            ax.app.assistant.notes
        );
        ax.ctx
            .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
        ax.frame(vec![]);
        ax.type_text("What did you make?");
        ax.key(egui::Key::Enter);
        wait(&mut ax, "the reply", |ax| {
            let items = &ax.app.assistant.conversation.items;
            let you_count = items
                .iter()
                .filter(|i| matches!(i, crate::assistant::Item::You { .. }))
                .count();
            let summary_count = items
                .iter()
                .filter(|i| matches!(i, crate::assistant::Item::Summary(_)))
                .count();
            ax.app.assistant.job.is_none()
                && !ax.app.assistant.conversation.state.busy()
                && summary_count >= you_count
        })?;
        // Settle the transcript scroll after the reply and summary card arrive
        // before scrolling up to click follow-up actions like "Undo run".
        ax.settle();
        let told = ax.app.assistant.history.iter().any(|m| {
            m.role == Speaker::User
                && m.content.iter().any(|p| {
                    matches!(p, Part::Text { text, .. } if text.contains("Datasheet → component: EXR-22") && text.contains("Its result"))
                })
        });
        assert!(told, "{:?}", ax.app.assistant.history);
        assert!(ax.app.assistant.notes.is_empty());
        // One undo takes the whole run back: drafts, pins and all.
        ax.chat_button("Undo run")?;
        ax.settle();
        assert_eq!((drafts(&ax), undo_line(&ax)), before);
    }
    Ok(())
}

/// Stop while the run waits on the generator choice, before anything is
/// made: the run ends stopped and the document is as it was. At 1024×640 by
/// the composer's Stop, at 1920×1080 by the run block's.
#[test]
fn stop_mid_run_leaves_the_document_unchanged() -> Fallible {
    for (size, which) in [(SMALL, 1), (LARGE, 0)] {
        let mut ax = app(size, script(Vec::new()))?;
        let revision = ax.app.engine.revision();
        let before = (drafts(&ax), undo_line(&ax));
        drop_datasheet(&mut ax)?;
        start(&mut ax)?;
        // Top-bar Stop (0), the run block's Stop (1), and the composer's Stop (2) below it.
        let mut stops: Vec<egui::Pos2> = ax
            .all(Role::Button, "Stop")
            .iter()
            .map(|n| n.center())
            .collect();
        stops.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert_eq!(stops.len(), 3);
        ax.click_at(stops[which + 1]);
        wait(&mut ax, "the run's end", |ax| {
            ax.app.assistant.run.is_none()
        })?;
        ax.settle();
        assert_eq!(ax.app.assistant.conversation.state, State::Stopped);
        assert_eq!(ax.app.engine.revision(), revision);
        assert_eq!((drafts(&ax), undo_line(&ax)), before);
        assert!(!ax.has(Role::Button, "Change"));
        assert!(
            ax.app.assistant.notes.iter().any(|n| n.contains("stopped")),
            "{:?}",
            ax.app.assistant.notes
        );
    }
    Ok(())
}

#[test]
fn just_chat_goes_on_as_chat() -> Fallible {
    let mut ax = app(LARGE, vec![text("Here is what the datasheet says.")])?;
    let revision = ax.app.engine.revision();
    drop_datasheet(&mut ax)?;
    ax.button("Just chat")?;
    ax.settle();
    assert!(ax.app.assistant.run.is_none());
    assert!(!ax.has(Role::Button, "Accept and continue"));
    ax.ctx
        .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
    ax.frame(vec![]);
    ax.type_text("What is its pitch?");
    ax.key(egui::Key::Enter);
    wait(&mut ax, "the reply", |ax| {
        ax.app.assistant.job.is_none() && !ax.app.assistant.conversation.state.busy()
    })?;
    assert_eq!(ax.app.assistant.conversation.state, State::Idle);
    let first = ax.app.assistant.history.first().ok_or("a message")?;
    assert!(
        first
            .content
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. }
            if text.contains("Just chat") && text.contains("What is its pitch?"))),
        "{first:?}"
    );
    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("what the datasheet says")),
        "{:?}",
        ax.texts
    );
    assert_eq!(ax.app.engine.revision(), revision);
    Ok(())
}

#[test]
fn create_from_datasheet_opens_the_chat_on_the_workflow_card() -> Fallible {
    for size in [SMALL, LARGE] {
        let mut ax = app(size, Vec::new())?;
        assert!(!ax.app.assistant.open);
        ax.button("Create from datasheet…")?;
        ax.settle();
        assert!(ax.app.assistant.shown());
        assert_eq!(ax.app.workflow_cards.offers(), 1);
        ax.find(Role::Label, "Datasheet → component")?;
        ax.find(Role::Button, "Accept and continue")?;
        // Pressed again while the card waits, it offers no second card.
        ax.button("Create from datasheet…")?;
        ax.settle();
        assert_eq!(ax.app.workflow_cards.offers(), 1);
    }
    Ok(())
}

/// The model's `assist.offer` for EXR-22 with the part number it read in
/// the message; the datasheet it leaves to the message's `@` file.
fn offer_reply() -> ModelReply {
    reply(
        vec![Part::ToolCall {
            id: "offer".into(),
            name: "show".into(),
            input: json!({"name": "assist.offer", "params": {
                "workflow": "test-step-runner",
                "inputs": {"part": "EXR-22"},
                "why": "You named the part and attached its datasheet."}}),
            malformed: None,
            replay: None,
        }],
        StopReason::ToolCalls,
    )
}

/// `@` in the composer lists the project folder's files by a fuzzy match;
/// Enter puts the one chosen in the message as a chip. The message "make a
/// part from @exr22.pdf, it's the EXR-22" gets one compact card with both
/// filled (the file from the chip, the part from the model's offer), and
/// Enter on it runs the workflow.
#[test]
fn a_message_with_an_at_file_fills_one_card_and_enter_runs_it() -> Fallible {
    for size in [SMALL, LARGE] {
        let replies: Vec<ModelReply> = [offer_reply(), text("I offered the datasheet workflow.")]
            .into_iter()
            .chain(script(Vec::new()))
            .collect();
        let mut ax = app(size, replies)?;
        let folder = ax.dir.path().join("datasheets");
        std::fs::create_dir_all(&folder)?;
        let pdf = folder.join("exr22.pdf");
        fixtures::exr22_datasheet(&pdf)?;
        ax.app.toggle_assistant(&ax.ctx.clone());
        ax.settle();
        ax.ctx
            .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
        ax.frame(vec![]);
        ax.type_text("make a part from @e2p");
        wait(&mut ax, "the file completion", |ax| {
            ax.has(Role::Button, "exr22.pdf")
        })?;
        // The list: the project folder's file, where it is.
        ax.find(Role::Button, "exr22.pdf")?;
        ax.key(egui::Key::Enter);
        assert_eq!(ax.app.assistant.composer, "make a part from @exr22.pdf ");
        assert_eq!(ax.app.assistant.files, vec![pdf.clone()]);
        ax.find(Role::Label, "@exr22.pdf")?;
        ax.find(Role::Button, "Remove exr22.pdf")?;
        ax.type_text("it's the EXR-22");
        ax.key(egui::Key::Enter);
        wait(&mut ax, "the filled card", |ax| {
            ax.has(Role::Button, "Accept and continue")
                && !ax
                    .all_prefix(Role::Button, "exr22.pdf · 2 pages")
                    .is_empty()
                && ax.app.assistant.job.is_none()
        })?;
        ax.settle();
        // One card, both filled, no field left to fill.
        assert_eq!(ax.app.workflow_cards.offers(), 1);
        ax.find(Role::TextInput, "Part name")?;
        // The model was told the file and its path with the message.
        let pdf_path = pdf.display().to_string();
        let told = ax.app.assistant.history.iter().any(|m| {
            m.role == Speaker::User
                && m.content.iter().any(
                    |p| matches!(p, Part::Text { text, .. } if text.contains("it's the EXR-22")),
                )
                && m.content.iter().any(|p| {
                    matches!(p, Part::Text { text, .. }
                    if text.contains("@exr22.pdf") && text.contains(&pdf_path))
                })
        });
        assert!(told, "{:?}", ax.app.assistant.history);
        ax.key(egui::Key::Enter);
        generator_choice(&mut ax)?;
        // The card gave the file from the chip and the part from the offer.
        let given = ax.find_prefix(Role::Label, "Datasheets: exr22.pdf · 2 pages")?;
        assert!(given.name.ends_with("Part name: EXR-22"), "{}", given.name);
        assert!(ax.app.assistant.run.is_some(), "the run goes on");
    }
    Ok(())
}

/// A path typed into the composer becomes a chip once a space follows it.
#[test]
fn a_typed_path_becomes_a_chip() -> Fallible {
    let mut ax = app(SMALL, Vec::new())?;
    let pdf = ax.dir.path().join("exr22.pdf");
    fixtures::exr22_datasheet(&pdf)?;
    ax.app.toggle_assistant(&ax.ctx.clone());
    ax.settle();
    ax.ctx
        .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
    ax.frame(vec![]);
    ax.type_text(&format!("read {} please", pdf.display()));
    ax.settle();
    assert_eq!(ax.app.assistant.composer, "read @exr22.pdf please");
    assert_eq!(ax.app.assistant.files, vec![pdf]);
    ax.button("Remove exr22.pdf")?;
    assert!(ax.app.assistant.files.is_empty());
    assert_eq!(ax.app.assistant.composer, "read please");
    Ok(())
}

/// Esc in the card's open file list closes the list and nothing else; Esc
/// again dismisses the card (Just chat), and the keyboard goes back to the
/// composer, so the next keys are the person's message, not the canvas's
/// shortcuts.
#[test]
fn esc_closes_the_cards_open_list_only_and_a_dismissed_card_hands_the_keyboard_to_the_composer()
-> Fallible {
    let mut ax = app(LARGE, Vec::new())?;
    drop_datasheet(&mut ax)?;
    let files = ax.find_prefix(Role::Button, "exr22.pdf · 2 pages")?.name;
    ax.click(Role::Button, &files)?;
    ax.settle();
    assert!(egui::Popup::is_any_open(&ax.ctx), "the file list is open");
    ax.key(egui::Key::Escape);
    ax.settle();
    assert!(!egui::Popup::is_any_open(&ax.ctx), "Esc closed the list");
    assert!(
        ax.has(Role::Button, "Accept and continue"),
        "and only the list: {}",
        ax.dump()
    );
    ax.key(egui::Key::Escape);
    ax.settle();
    assert!(!ax.has(Role::Button, "Accept and continue"), "dismissed");
    assert_eq!(
        ax.ctx.memory(|m| m.focused()),
        Some(crate::assistant::Assistant::composer_id())
    );
    let revision = ax.app.engine.revision();
    ax.type_text("so");
    ax.settle();
    assert_eq!(ax.app.assistant.composer, "so");
    assert_eq!(
        ax.app.engine.revision(),
        revision,
        "nothing reached the canvas"
    );
    Ok(())
}

#[test]
fn stop_drops_held_project_new_and_unblocks_worker() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    ax.app.assistant.new_held = Some(crate::assistant::worker::ToolRequest {
        verb: "project.new".into(),
        input: serde_json::json!({}),
        reply: reply_tx,
        run: None,
    });
    // Make document dirty so ask_new_for_run opens the unsaved prompt.
    let rev = ax.app.engine.revision();
    ax.app.engine.apply(
        rev,
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Dirty".into(),
            },
        ),
    )?;
    ax.app.files.observe(&ax.app.engine, 0.0);
    assert!(ax.app.files.ask_new_for_run());
    assert!(ax.app.files.prompting());

    ax.app.files.cancel_run_new();
    ax.app.assistant.stop();
    assert!(ax.app.assistant.new_held.is_none());
    assert!(
        !ax.app.files.prompting(),
        "unsaved-changes prompt must close on Stop"
    );
    assert!(
        matches!(
            reply_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ),
        "dropped sender must immediately disconnect and unblock WindowDesk::ask"
    );
    Ok(())
}

#[test]
fn undo_plugin_run_does_not_over_undo_into_earlier_run_with_same_label() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    // Run 1 commits a grouped step labelled "Part design".
    ax.app.engine.begin_group("Part design")?;
    let rev = ax.app.engine.revision();
    ax.app.engine.apply(
        rev,
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Run1".into(),
            },
        ),
    )?;
    ax.app.engine.end_group();
    let after_run1_len = ax.app.engine.undo_len();

    // Run 2 starts at `after_run1_len` and commits ONE step with the same label
    // even though it has two checkpoint labels recorded.
    ax.app.engine.begin_group("Part design")?;
    let rev = ax.app.engine.revision();
    ax.app.engine.apply(
        rev,
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Run2".into(),
            },
        ),
    )?;
    ax.app.engine.end_group();
    let after_run2 = ax.app.engine.revision();

    let key = ax
        .app
        .assistant
        .blocks
        .add(crate::run_blocks::RunBlock::new("Part design"));
    for label in ["Part design", "Part design"] {
        ax.app.assistant.runs.push(crate::assistant::RunDone {
            run: format!("plugin:{key}"),
            label: label.into(),
            after: after_run2,
            base_undo_len: after_run1_len,
        });
    }
    ax.app
        .assistant
        .blocks
        .outbox
        .push(crate::run_blocks::RunAction::UndoRun { key });
    ax.app.serve_blocks();
    assert_eq!(
        ax.app.engine.project().name,
        "Run1",
        "undo_plugin_run must stop at Run 2's starting undo depth and never undo Run 1"
    );
    assert_eq!(ax.app.engine.undo_len(), after_run1_len);
    Ok(())
}
