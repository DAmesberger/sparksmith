//! The assistant chat in the whole app, driven through its accessibility
//! tree on a scripted model (no network): the column opens by its key and
//! its application-bar button, folds, docks left and keeps the canvas room
//! at 1024×640; a message runs one turn whose tool rows, reply and summary
//! card show, whose edits undo as one step from the card; an Ask waits for
//! the person; Stop ends a turn.
use super::super::ax_harness::{Ax, Fallible};
use crate::assistant::worker::ChatModel;
use crate::assistant::{Item, RowState, State};
use crate::shell::Workspace;
use egui::accesskit::Role;
use serde_json::{Value, json};
use sparksmith_assist::model::{
    ModelBackend, ModelProfile, ModelReply, ModelRequest, Part, StopReason,
};
use sparksmith_assist::usage::Usage;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SMALL: egui::Vec2 = egui::vec2(1024.0, 640.0);
const LARGE: egui::Vec2 = egui::vec2(1920.0, 1080.0);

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
            input_tokens: 1_000,
            output_tokens: 50,
            ..Usage::default()
        },
        usage_estimated: false,
        relay_meta: None,
    }
}

fn text(text: &str) -> ModelReply {
    reply(vec![Part::text(text)], StopReason::EndTurn)
}

fn tool(verb: &str, input: Value) -> ModelReply {
    reply(
        vec![Part::ToolCall {
            id: "c1".into(),
            name: verb.into(),
            input,
            malformed: None,
            replay: None,
        }],
        StopReason::ToolCalls,
    )
}

/// The app on the demo board at `window`, its chat on `replies`.
fn chat(window: egui::Vec2, replies: Vec<ModelReply>) -> Fallible<Ax> {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = window;
    let script = Arc::new(Mutex::new(VecDeque::from(replies)));
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::openai_compatible("scripted", 32_768),
        connect: Arc::new(move || {
            Ok(Box::new(Script(Arc::clone(&script))) as Box<dyn ModelBackend>)
        }),
    });
    ax.settle();
    Ok(ax)
}

fn shift_command() -> egui::Modifiers {
    egui::Modifiers::COMMAND | egui::Modifiers::SHIFT
}

/// Open the column with ⇧⌘A, type `message` into the composer (focused on
/// opening) and press Enter.
fn send(ax: &mut Ax, message: &str) -> Fallible {
    if !ax.app.assistant.shown() {
        ax.key_with(egui::Key::A, shift_command());
    }
    // A click on a card's button took the keyboard: back to the composer.
    ax.ctx
        .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
    ax.frame(vec![]);
    ax.type_text(message);
    ax.key(egui::Key::Enter);
    Ok(())
}

fn idle(ax: &Ax) -> bool {
    let items = &ax.app.assistant.conversation.items;
    let you_count = items
        .iter()
        .filter(|i| matches!(i, Item::You { .. }))
        .count();
    let summary_count = items
        .iter()
        .filter(|i| matches!(i, Item::Summary(_)))
        .count();
    !ax.app.assistant.conversation.state.busy()
        && ax.app.assistant.job.is_none()
        && summary_count >= you_count
}

/// A via on the demo board's first net at `x`, as `apply` takes it.
fn add_via(ax: &Ax, x: f64) -> Value {
    let net = ax.app.engine.project().nets.first().map_or(0, |n| n.id);
    json!({"expected_revision": ax.app.engine.revision(), "operations": [{"op": "layout.add_via",
        "params": {"via": {"net": net, "position": [x, 1.0], "drill": 0.3, "diameter": 0.6,
        "span": "through", "tenting": "both"}}}]})
}

#[test]
fn the_column_opens_by_key_and_button_folds_docks_and_leaves_the_canvas_room() -> Fallible {
    let mut ax = chat(SMALL, vec![])?;
    assert!(!ax.has(Role::Button, "Close the assistant"));
    ax.key_with(egui::Key::A, shift_command());
    let close = ax.find(Role::Button, "Close the assistant")?;
    // Docked at the right edge, within its widths.
    assert!(close.rect.right() > SMALL.x - 60.0, "{:?}", close.rect);
    let send = ax.find(Role::Button, "Send")?;
    assert!(send.disabled, "nothing typed yet");
    let left = send.rect.left().min(close.rect.left());
    assert!(
        SMALL.x - left <= crate::assistant::MAX_WIDTH,
        "{}",
        ax.dump()
    );
    // The canvas keeps the rest: the application bar and ribbon still show.
    ax.find_prefix(Role::Button, "Command palette")?;
    // Fold to the strip via the `…` overflow menu, and back.
    ax.button("Assistant menu")?;
    ax.settle();
    ax.button("Fold the assistant")?;
    let unfold = ax.find(Role::Button, "Unfold the assistant")?;
    assert!(unfold.rect.left() > SMALL.x - crate::assistant::STRIP_WIDTH - 1.0);
    assert!(!ax.has(Role::Button, "Send"));
    ax.button("Unfold the assistant")?;
    // Dock left via the `…` overflow menu.
    ax.button("Assistant menu")?;
    ax.settle();
    ax.button("Dock the assistant left")?;
    ax.settle();
    let close = ax.find(Role::Button, "Close the assistant")?;
    assert!(
        close.rect.right() < crate::assistant::MAX_WIDTH + 20.0,
        "{:?}",
        close.rect
    );
    ax.button("Close the assistant")?;
    assert!(!ax.has(Role::Button, "Send"));
    // The application bar's button opens it again; so does the key.
    ax.click(Role::Button, "Show Assistant (⇧⌘A)")
        .or_else(|_| ax.click(Role::Button, "Show Assistant (Ctrl+Shift+A)"))?;
    ax.find(Role::Button, "Send")?;
    ax.key_with(egui::Key::A, shift_command());
    assert!(!ax.has(Role::Button, "Send"));
    Ok(())
}

#[test]
fn a_message_is_one_turn_whose_edits_undo_as_one_step_from_its_card() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let start = ax.app.engine.revision();
    let vias = ax.app.engine.project().vias.len();
    let first = add_via(&ax, 1.0);
    let mut second = add_via(&ax, 2.0);
    second["expected_revision"] = json!(start + 1);
    if let Some(model) = &ax.app.assistant.model {
        let script = vec![
            tool("query", json!({"name": "view.context"})),
            tool("apply", first),
            tool("apply", second),
            text("Added **two vias** on the first net."),
        ];
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        ax.app.assistant.model = Some(ChatModel {
            profile: model.profile.clone(),
            connect: Arc::new(move || {
                Ok(Box::new(Script(Arc::clone(&script))) as Box<dyn ModelBackend>)
            }),
        });
    }
    send(&mut ax, "Add two vias")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    let assistant = &ax.app.assistant;
    assert_eq!(
        assistant.conversation.state,
        State::Idle,
        "{:?}",
        assistant.conversation.items
    );
    let items = &assistant.conversation.items;
    assert!(matches!(&items[0], Item::You { text, context, .. }
        if text == "Add two vias" && context.starts_with("PCB · Layout")));
    let rows: Vec<(&str, &RowState)> = items
        .iter()
        .filter_map(|i| match i {
            Item::Call(row) => Some((row.line.as_str(), &row.state)),
            _ => None,
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("query view.context", &RowState::Done),
            ("apply layout.add_via", &RowState::Done),
            ("apply layout.add_via", &RowState::Done),
        ]
    );
    // The reply, the card and the rows show.
    assert!(
        ax.texts.iter().any(|t| t.contains("two vias")),
        "{:?}",
        ax.texts
    );
    assert!(
        ax.texts.iter().any(|t| t == "Done · 1 undo step"),
        "{:?}",
        ax.texts
    );
    assert!(
        ax.texts.iter().any(|t| t == "Vias: 2 added"),
        "{:?}",
        ax.texts
    );
    assert_eq!(ax.app.engine.project().vias.len(), vias + 2);
    assert_eq!(
        ax.app.engine.undo_step().map(|s| s.line()).as_deref(),
        Some("AI assistant: Add two vias")
    );
    // Show selects what it made; Undo turn takes both back as one step.
    ax.button("Show")?;
    ax.settle();
    ax.button("Undo turn")?;
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias);
    assert!(ax.find(Role::Button, "Undo turn")?.disabled);
    // The model's history keeps the conversation for the next message.
    assert_eq!(ax.app.assistant.history.len(), 8);
    Ok(())
}

#[test]
fn an_ask_waits_for_the_person_and_deny_tells_the_model() -> Fallible {
    let mut ax = chat(
        SMALL,
        vec![
            tool("act", json!({"name": "project.save", "params": {}})),
            text("I left the file as it was."),
        ],
    )?;
    send(&mut ax, "Save it")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Deny"))?;
    assert_eq!(ax.app.assistant.conversation.state, State::Waiting);
    assert!(
        ax.texts.iter().any(|t| t == "Allow: Save the project?"),
        "{:?}",
        ax.texts
    );
    ax.button("Deny")?;
    ax.until("the turn's end", idle)?;
    let refused = ax.app.assistant.conversation.items.iter().any(|i| {
        matches!(i, Item::Call(row) if row.state == RowState::Refused && row.reply.contains("gate.denied"))
    });
    assert!(refused, "{:?}", ax.app.assistant.conversation.items);
    assert!(!ax.path().exists() || ax.app.assistant.conversation.state == State::Idle);
    Ok(())
}

#[test]
fn stop_ends_a_turn_waiting_on_the_person_and_the_next_message_runs() -> Fallible {
    let mut ax = chat(
        LARGE,
        vec![
            tool("act", json!({"name": "project.save", "params": {}})),
            text("unused"),
            text("Still here."),
        ],
    )?;
    send(&mut ax, "Save it")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Stop"))?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Deny"))?;
    let mut stops: Vec<egui::Pos2> = ax
        .all(Role::Button, "Stop")
        .iter()
        .map(|n| n.center())
        .collect();
    stops.sort_by(|a, b| a.y.total_cmp(&b.y));
    assert!(
        stops.len() >= 2,
        "both the top bar and the assistant composer should offer Stop"
    );
    if let Some(&composer_stop) = stops.last() {
        ax.click_at(composer_stop);
    }
    ax.until("the turn's end", idle)?;
    assert_eq!(ax.app.assistant.conversation.state, State::Stopped);
    assert!(
        ax.texts.iter().any(|t| t == "Stopped by you."),
        "{:?}",
        ax.texts
    );
    send(&mut ax, "Are you there?")?;
    ax.until("the second turn's end", idle)?;
    assert!(
        ax.app
            .assistant
            .conversation
            .items
            .iter()
            .any(|i| matches!(i, Item::Reply(t) if t == "unused" || t == "Still here.")),
        "{:?}",
        ax.app.assistant.conversation.items
    );
    Ok(())
}

#[test]
fn a_new_project_starts_an_empty_conversation() -> Fallible {
    let mut ax = chat(SMALL, vec![text("Hello.")])?;
    send(&mut ax, "Hi")?;
    ax.until("the turn's end", idle)?;
    assert!(!ax.app.assistant.conversation.items.is_empty());
    ax.app.document_replaced();
    assert!(ax.app.assistant.conversation.items.is_empty());
    assert!(ax.app.assistant.history.is_empty());
    Ok(())
}

#[test]
fn untitled_document_replaced_never_collides_and_save_migrates_chat() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut ax = chat(SMALL, vec![text("First reply."), text("Second reply.")])?;
    ax.app.assistant.data_dir = Some(dir.path().to_path_buf());
    let doc = ax.app.engine.to_file();

    // Replace the initial saved demo project with a first untitled document (`path: None`).
    ax.app.replace(doc.clone(), None, None, false, None);
    assert!(ax.app.files.path().is_none());
    let first_key = ax.app.assistant.threads.project_key().to_owned();
    assert!(ax.app.assistant.threads.is_untitled());

    send(&mut ax, "Hello untitled one")?;
    ax.until("first untitled turn finishes", idle)?;
    assert!(!ax.app.assistant.history.is_empty());
    // Untitled chat must never create files in assistant-threads/.
    assert!(
        !dir.path().join("assistant-threads").exists(),
        "untitled session must not persist thread files to disk"
    );

    // Replacing with another untitled document allocates a distinct unique key
    // and starts completely clean (APP-01).
    ax.app.replace(doc.clone(), None, None, false, None);
    assert!(ax.app.files.path().is_none());
    let second_key = ax.app.assistant.threads.project_key().to_owned();
    assert!(ax.app.assistant.threads.is_untitled());
    assert_ne!(
        first_key, second_key,
        "each untitled document must receive a distinct unique identity"
    );
    assert!(ax.app.assistant.conversation.items.is_empty());
    assert!(ax.app.assistant.history.is_empty());

    // Chat in the second untitled document, then save it to a real path (APP-02):
    // threads migrate in place and persist under the saved path.
    send(&mut ax, "Design a 3V3 rail")?;
    ax.until("second untitled turn finishes", idle)?;
    let expected_history = ax.app.assistant.history.clone();
    assert!(!expected_history.is_empty());

    let saved_path = dir.path().join("saved-board.sparksmith");
    let saved_key = saved_path.display().to_string();
    ax.app
        .files
        .adopt(&ax.app.engine, Some(saved_path.clone()), None, false)?;
    ax.app.sync_assistant_project_path();
    assert_eq!(ax.app.assistant.threads.project_key(), saved_key);
    assert!(!ax.app.assistant.threads.is_untitled());
    assert_eq!(ax.app.assistant.history, expected_history);

    // Opening a brand-new untitled document clears chat, and reopening the saved
    // path via `replace` restores the migrated conversation from disk.
    ax.app.replace(doc.clone(), None, None, false, None);
    assert!(ax.app.assistant.history.is_empty());
    ax.app.replace(doc, Some(saved_path), None, false, None);
    assert_eq!(ax.app.assistant.threads.project_key(), saved_key);
    assert_eq!(ax.app.assistant.history, expected_history);
    Ok(())
}

#[test]
fn allow_for_this_session_lets_the_entry_run_without_asking_again() -> Fallible {
    let save = || tool("act", json!({"name": "project.save", "params": {}}));
    let mut ax = chat(
        LARGE,
        vec![save(), text("Saved."), save(), text("Saved again.")],
    )?;
    send(&mut ax, "Save it")?;
    ax.until("the Ask card", |ax| {
        ax.has(Role::Button, "Allow for this session")
    })?;
    ax.button("Allow for this session")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "Allowed for this session."),
        "{:?}",
        ax.texts
    );
    send(&mut ax, "Save again")?;
    ax.until("the second turn's end", idle)?;
    let items = &ax.app.assistant.conversation.items;
    let cards = items.iter().filter(|i| matches!(i, Item::Ask(_))).count();
    assert_eq!(cards, 1, "the second save asked nobody: {items:?}");
    let saved = items
        .iter()
        .filter(|i| matches!(i, Item::Call(row) if row.state == RowState::Done))
        .count();
    assert_eq!(saved, 2, "{items:?}");
    Ok(())
}

#[test]
fn the_chat_publishes_into_the_project_unasked_and_asks_to_publish_to_a_library() -> Fallible {
    let reach = sparksmith_assist::chat::ChatLibrary::locate()?.reach;
    assert!(reach.unasked("library.publish"));
    assert!(!reach.unasked("library.promote"));
    assert!(!reach.unasked("library.publish_to_folder"));
    // No limits on a run the person set none on.
    assert_eq!(
        sparksmith_assist::settings::run_budget(None),
        sparksmith_assist::model::Budget::default()
    );
    Ok(())
}

#[test]
fn the_chat_moves_the_view_without_asking_by_default() -> Fallible {
    let mut ax = chat(
        SMALL,
        vec![
            tool(
                "show",
                json!({"name": "view.open", "params": {"workspace": "schematic"}}),
            ),
            text("Opened."),
        ],
    )?;
    send(&mut ax, "Show me the schematic")?;
    ax.until("the turn's end", idle)?;
    assert!(
        !ax.has(Role::Button, "Allow once"),
        "no Ask card for moving the view"
    );
    assert_eq!(ax.app.workspace, Workspace::Schematic);
    Ok(())
}

/// Put `replies` next in the chat's script.
fn script(ax: &mut Ax, replies: Vec<ModelReply>) {
    if let Some(model) = &ax.app.assistant.model {
        let script = Arc::new(Mutex::new(VecDeque::from(replies)));
        ax.app.assistant.model = Some(ChatModel {
            profile: model.profile.clone(),
            connect: Arc::new(move || {
                Ok(Box::new(Script(Arc::clone(&script))) as Box<dyn ModelBackend>)
            }),
        });
    }
}

fn rename(ax: &mut Ax, name: &str) -> Fallible {
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject { name: name.into() },
        ),
    )?;
    ax.settle();
    Ok(())
}

fn save_in_window(ax: &mut Ax) -> Fallible {
    ax.app.files.request(crate::file_ui::Action::Save);
    ax.until("the save", |ax| {
        !ax.app.files.busy() && !ax.app.files.dirty()
    })
}

/// Review finding 8, through the real chat approval: with project A open
/// and unsaved, an approved chat open of B is refused and nothing moves.
/// Once A is saved, the approved open moves the window to B, its file,
/// saved state and recovery included, and the conversation carries on;
/// the next desktop Save writes B, never A.
#[test]
fn an_approved_chat_open_moves_the_window_to_the_opened_file() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let a = ax.path();
    let b = a.with_file_name("other.sparksmith");
    let mut other = sparksmith_core::Engine::demo()?;
    other.apply(
        other.revision(),
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Board B".into(),
            },
        ),
    )?;
    sparksmith_io::write_project(&b, &other.to_file())?;
    rename(&mut ax, "Board A")?;
    assert!(ax.app.files.dirty());

    let open = |ax: &Ax| {
        tool(
            "act",
            json!({"name": "project.open", "params": {
                "path": b.display().to_string(),
                "expected_revision": ax.app.engine.revision()}}),
        )
    };
    let first = open(&ax);
    script(&mut ax, vec![first, text("It has unsaved changes.")]);
    send(&mut ax, "Open the other board")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Allow once"))?;
    ax.button("Allow once")?;
    ax.until("the turn's end", idle)?;
    let refused = ax.app.assistant.conversation.items.iter().any(|i| {
        matches!(i, Item::Call(row) if row.state == RowState::Refused && row.reply.contains("unsaved changes"))
    });
    assert!(refused, "{:?}", ax.app.assistant.conversation.items);
    assert_eq!(ax.app.engine.project().name, "Board A");
    assert_eq!(ax.app.files.path(), Some(a.as_path()));
    assert!(ax.app.files.dirty());

    save_in_window(&mut ax)?;
    let second = open(&ax);
    script(&mut ax, vec![second, text("Opened.")]);
    send(&mut ax, "Open the other board now")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Allow once"))?;
    ax.button("Allow once")?;
    ax.until("the turn's end", idle)?;
    assert_eq!(ax.app.engine.project().name, "Board B");
    assert_eq!(ax.app.files.path(), Some(b.as_path()));
    assert!(!ax.app.files.dirty());
    // The assistant's own open keeps its conversation.
    assert!(
        ax.app
            .assistant
            .conversation
            .items
            .iter()
            .any(|i| matches!(i, Item::Reply(t) if t == "Opened.")),
        "{:?}",
        ax.app.assistant.conversation.items
    );

    rename(&mut ax, "Board B, edited")?;
    save_in_window(&mut ax)?;
    assert_eq!(
        sparksmith_io::read_project(&b)?.project.name,
        "Board B, edited"
    );
    assert_eq!(sparksmith_io::read_project(&a)?.project.name, "Board A");
    Ok(())
}

/// A person's edit made while a turn waits on them is not the assistant's:
/// the summary lists the turn's own changes, and the person's beside them.
#[test]
fn an_edit_made_during_a_turn_is_not_counted_as_the_assistants() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let start = ax.app.engine.revision();
    let vias = ax.app.engine.project().vias.len();
    let first = add_via(&ax, 1.0);
    let mut second = add_via(&ax, 2.0);
    // After the assistant's first via and the person's.
    second["expected_revision"] = json!(start + 2);
    script(
        &mut ax,
        vec![
            tool("apply", first),
            tool("act", json!({"name": "project.save", "params": {}})),
            tool("apply", second),
            text("Added two vias."),
        ],
    );
    send(&mut ax, "Add two vias")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Deny"))?;
    // The person adds a via of their own while the card waits.
    let net = ax.app.engine.project().nets.first().map_or(0, |n| n.id);
    let rules = ax.app.engine.project().rules.effective();
    let via = sparksmith_core::layout::via::ViaRequest::through(&rules, net, [3.0, 1.0]);
    let theirs =
        sparksmith_core::Operation::Layout(sparksmith_core::layout::LayoutCommand::AddVia { via });
    ax.app.engine.apply(ax.app.engine.revision(), theirs)?;
    ax.button("Deny")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias + 3);
    let summary = ax
        .app
        .assistant
        .conversation
        .items
        .iter()
        .find_map(|i| match i {
            Item::Summary(card) => Some(card.clone()),
            _ => None,
        })
        .ok_or("no summary card")?;
    assert_eq!(summary.changes, ["Vias: 2 added"]);
    assert_eq!(summary.others, ["Vias: 1 added"]);
    assert!(
        ax.texts.iter().any(|t| t == "Changed outside this turn:"),
        "{:?}",
        ax.texts
    );
    // Show selects the assistant's two vias, not the person's.
    assert_eq!(summary.show.len(), 2);
    Ok(())
}

/// A turn stops at a limit the person set with a card that names the
/// limit, says what was done so far and the tokens used, and offers
/// Continue, which runs one more turn on the person's click.
#[test]
fn a_turn_at_the_persons_limit_says_which_and_continues_on_their_click() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let start = ax.app.engine.revision();
    let vias = ax.app.engine.project().vias.len();
    let first = add_via(&ax, 1.0);
    let mut second = add_via(&ax, 2.0);
    second["expected_revision"] = json!(start + 1);
    let script = Arc::new(Mutex::new(VecDeque::from(vec![
        tool("apply", first),
        tool("apply", second),
        text("Both vias are in."),
    ])));
    if let Some(model) = &ax.app.assistant.model {
        ax.app.assistant.model = Some(ChatModel {
            profile: model.profile.clone(),
            connect: Arc::new(move || {
                Ok(Box::new(Script(Arc::clone(&script))) as Box<dyn ModelBackend>)
            }),
        });
    }
    ax.app.assistant.model_limits = Some(sparksmith_assist::settings::Limits {
        requests: 2,
        output_tokens: 200_000,
        total_tokens: 4_000_000,
        minutes: 45,
    });
    send(&mut ax, "Add two vias")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias + 2);
    for line in [
        "Stopped at a limit · 1 undo step",
        "Your limit of 2 model requests was reached.",
        "Done so far:",
        "Vias: 2 added",
        // Two requests of 1 000 tokens in and 50 out on unknown/local model; no price anywhere.
        "This turn: 2000 in, 100 out",
        "This conversation: 2000 in, 100 out",
    ] {
        assert!(ax.texts.iter().any(|t| t == line), "{line}: {:?}", ax.texts);
    }
    assert!(
        !ax.texts
            .iter()
            .any(|t| t.contains("USD") || t.contains('$') || t.contains("est.")),
        "{:?}",
        ax.texts
    );
    let go = ax.find(Role::Button, crate::assistant::CONTINUE)?;
    assert!(!go.disabled);
    // Nothing runs until the person clicks.
    let messages = |ax: &Ax| {
        ax.app
            .assistant
            .conversation
            .items
            .iter()
            .filter(|i| matches!(i, Item::You { .. }))
            .count()
    };
    ax.settle();
    assert_eq!(messages(&ax), 1);
    ax.button(crate::assistant::CONTINUE)?;
    ax.until("the continued turn's end", idle)?;
    ax.settle();
    let conversation = &ax.app.assistant.conversation;
    assert_eq!(conversation.state, State::Idle, "{:?}", conversation.items);
    assert!(matches!(
        conversation.items.iter().rev().find(|i| matches!(i, Item::You { .. })),
        Some(Item::You { text, .. }) if text == crate::assistant::CONTINUE_MESSAGE
    ));
    assert!(
        ax.texts
            .iter()
            .any(|t| t == "This conversation: 3000 in, 150 out"),
        "{:?}",
        ax.texts
    );
    // The first card's Continue is used up.
    let buttons = ax.all(Role::Button, crate::assistant::CONTINUE);
    assert!(buttons.iter().all(|b| b.disabled), "{buttons:?}");
    Ok(())
}

/// With no limits of the person's (the default) a turn runs to its answer
/// and its card offers no Continue.
#[test]
fn without_the_persons_limits_a_turn_is_not_stopped_and_offers_no_continue() -> Fallible {
    let replies: Vec<ModelReply> = (0..45)
        .map(|_| tool("query", json!({"name": "view.context"})))
        .chain([text("Read it all.")])
        .collect();
    let mut ax = chat(LARGE, replies)?;
    send(&mut ax, "Read the board forty-five times")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    let conversation = &ax.app.assistant.conversation;
    assert_eq!(conversation.state, State::Idle, "{:?}", conversation.items);
    assert!(ax.texts.iter().any(|t| t == "Done · nothing changed"));
    assert!(!ax.has(Role::Button, crate::assistant::CONTINUE));
    Ok(())
}

/// The summary card of the conversation's last turn.
fn last_summary(ax: &Ax) -> Fallible<crate::assistant::TurnSummary> {
    ax.app
        .assistant
        .conversation
        .items
        .iter()
        .rev()
        .find_map(|i| match i {
            Item::Summary(card) => Some(card.clone()),
            _ => None,
        })
        .ok_or_else(|| "no summary card".into())
}

/// A via of the person's own on the demo board's first net at `x`.
fn persons_via(ax: &mut Ax, x: f64) -> Fallible {
    let net = ax.app.engine.project().nets.first().map_or(0, |n| n.id);
    let rules = ax.app.engine.project().rules.effective();
    let via = sparksmith_core::layout::via::ViaRequest::through(&rules, net, [x, 1.0]);
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Layout(sparksmith_core::layout::LayoutCommand::AddVia { via }),
    )?;
    Ok(())
}

/// One hosted call of the chat, as its worker sends it, under `grant`.
fn hosted_call(
    ax: &mut Ax,
    entry: &str,
    params: Value,
    grant: sparksmith_automation::Grant,
) -> Fallible<Value> {
    use crate::assistant::worker::{RunCall, ToolRequest};
    let (reply, answer) = std::sync::mpsc::channel();
    ax.app.run_chat_call(
        &ax.ctx,
        ToolRequest {
            verb: entry.into(),
            input: params,
            reply,
            run: Some(RunCall {
                grant,
                turn: None,
                entry: true,
                dry_run: false,
            }),
        },
        true,
    );
    Ok(answer
        .recv_timeout(std::time::Duration::from_secs(2))?
        .envelope)
}

/// Review, turn ownership: a read between the person's edit and the
/// assistant's next one does not make the person's edit the assistant's.
/// The card counts the assistant's two vias, the person's beside them,
/// and Show selects only the assistant's.
#[test]
fn a_read_after_the_persons_edit_does_not_make_it_the_assistants() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let start = ax.app.engine.revision();
    let vias = ax.app.engine.project().vias.len();
    let first = add_via(&ax, 1.0);
    let mut second = add_via(&ax, 2.0);
    second["expected_revision"] = json!(start + 2);
    script(
        &mut ax,
        vec![
            tool("apply", first),
            tool("act", json!({"name": "project.save", "params": {}})),
            tool("query", json!({"name": "view.context"})),
            tool("apply", second),
            text("Added two vias."),
        ],
    );
    send(&mut ax, "Add two vias")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Deny"))?;
    persons_via(&mut ax, 3.0)?;
    ax.button("Deny")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias + 3);
    let summary = last_summary(&ax)?;
    assert_eq!(summary.changes, ["Vias: 2 added"]);
    assert_eq!(summary.others, ["Vias: 1 added"]);
    assert_eq!(summary.show.len(), 2);
    let persons = ax
        .app
        .engine
        .project()
        .vias
        .iter()
        .find(|v| (v.position.to_mm_f64()[0] - 3.0).abs() < 1e-9);
    let persons = persons.map(|v| v.id).ok_or("the person's via")?;
    assert!(!summary.show.contains(&persons), "{:?}", summary.show);
    Ok(())
}

/// Review, Undo turn: after the assistant's via, the person's, then the
/// assistant's again, the turn is two undo steps with the person's between
/// them. The card says so and offers no Undo turn, so nothing of the
/// person's is taken back and nothing of the assistant's is left behind
/// by a partial undo.
#[test]
fn undo_turn_is_off_when_the_persons_edit_came_between() -> Fallible {
    let mut ax = chat(LARGE, vec![])?;
    let start = ax.app.engine.revision();
    let vias = ax.app.engine.project().vias.len();
    let first = add_via(&ax, 1.0);
    let mut second = add_via(&ax, 2.0);
    second["expected_revision"] = json!(start + 2);
    script(
        &mut ax,
        vec![
            tool("apply", first),
            tool("act", json!({"name": "project.save", "params": {}})),
            tool("apply", second),
            text("Added two vias."),
        ],
    );
    send(&mut ax, "Add two vias")?;
    ax.until("the Ask card", |ax| ax.has(Role::Button, "Deny"))?;
    persons_via(&mut ax, 3.0)?;
    ax.button("Deny")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    let summary = last_summary(&ax)?;
    assert_eq!(summary.steps, 2);
    assert!(
        ax.texts.iter().any(|t| t == "Done · 2 undo steps"),
        "{:?}",
        ax.texts
    );
    assert!(
        ax.texts
            .iter()
            .any(|t| t.starts_with("You edited between the assistant's changes")),
        "{:?}",
        ax.texts
    );
    assert!(ax.find(Role::Button, "Undo turn")?.disabled);
    // The action itself refuses too, whatever sends it.
    ax.app.assistant_action(
        &ax.ctx.clone(),
        crate::assistant::Action::UndoTurn(summary.id),
    );
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias + 3);
    // A turn without the person's edit between still undoes as one step.
    let one = add_via(&ax, 4.0);
    script(&mut ax, vec![tool("apply", one), text("Added one.")]);
    send(&mut ax, "Add one more")?;
    ax.until("the turn's end", idle)?;
    ax.settle();
    let summary = last_summary(&ax)?;
    assert_eq!(summary.steps, 1);
    assert!(
        ax.all(Role::Button, "Undo turn")
            .iter()
            .any(|n| !n.disabled),
        "the last turn's Undo turn is offered"
    );
    ax.app.assistant_action(
        &ax.ctx.clone(),
        crate::assistant::Action::UndoTurn(summary.id),
    );
    ax.settle();
    assert_eq!(ax.app.engine.project().vias.len(), vias + 3);
    Ok(())
}

/// Review finding 17: an approved rename and an approved New in one frame.
/// The window has not looked at the rename when New arrives; New is still
/// refused, and the rename and its undo stay.
#[test]
fn a_new_project_right_after_an_unseen_edit_is_refused() -> Fallible {
    use sparksmith_automation::{Grant, Mode};
    let mut ax = chat(LARGE, vec![])?;
    save_in_window(&mut ax)?;
    assert!(!ax.app.files.dirty());
    let all = || Grant::new(Mode::AllowAll, []);
    let rename = hosted_call(
        &mut ax,
        "project.rename",
        json!({"name": "Unsaved same-frame edit"}),
        all(),
    )?;
    assert_eq!(rename["ok"], true, "{rename}");
    let new = hosted_call(&mut ax, "project.new", json!({}), all())?;
    assert_eq!(new["ok"], false, "{new}");
    assert_eq!(ax.app.engine.project().name, "Unsaved same-frame edit");
    assert!(ax.app.engine.can_undo());
    ax.settle();
    assert!(ax.app.files.dirty());
    assert_eq!(ax.app.files.path(), Some(ax.path().as_path()));
    Ok(())
}

/// Review finding 17: a hosted Save, then the window's Save, of one board
/// keep its one identity, on disk and in the engine, and after reopening.
#[test]
fn a_hosted_save_and_a_window_save_keep_one_identity() -> Fallible {
    use sparksmith_automation::{Grant, Mode};
    let mut ax = chat(LARGE, vec![])?;
    assert!(ax.app.engine.project().production.project_id.is_none());
    let path = ax.path();
    let folder = path.parent().ok_or("parent")?.to_path_buf();
    let saved = hosted_call(
        &mut ax,
        "project.save",
        json!({}),
        Grant::new(Mode::AllowAll, [folder]),
    )?;
    assert_eq!(saved["ok"], true, "{saved}");
    let first = sparksmith_io::read_project(&path)?
        .project
        .production
        .project_id;
    assert!(first.is_some());
    assert_eq!(ax.app.engine.project().production.project_id, first);
    // Saved again unedited, as the review did: an edit between would hide
    // a stale copy, since the window takes the engine's document on it.
    ax.app.files.request(crate::file_ui::Action::Save);
    ax.until("the save", |ax| !ax.app.files.busy())?;
    let reopened = sparksmith_io::read_project(&path)?;
    assert_eq!(reopened.project.production.project_id, first);
    rename(&mut ax, "Saved again")?;
    save_in_window(&mut ax)?;
    let reopened = sparksmith_io::read_project(&path)?;
    assert_eq!(reopened.project.name, "Saved again");
    assert_eq!(reopened.project.production.project_id, first);
    assert_eq!(ax.app.engine.project().production.project_id, first);
    Ok(())
}

/// Review, document switch: a project opened or started by another client
/// ends the conversation about the one it replaced, as File › Open does;
/// one the conversation itself opened keeps it.
#[test]
fn another_clients_open_ends_the_conversation() -> Fallible {
    use sparksmith_automation::FileChange;
    let mut ax = chat(LARGE, vec![text("Hello.")])?;
    send(&mut ax, "Hi")?;
    ax.until("the turn's end", idle)?;
    let spoken = |ax: &Ax| {
        ax.app
            .assistant
            .conversation
            .items
            .iter()
            .any(|i| matches!(i, Item::Reply(t) if t == "Hello."))
    };
    assert!(spoken(&ax));
    let revision = ax.app.engine.revision();
    ax.app
        .file_changes(vec![FileChange::New { revision }], true);
    assert!(spoken(&ax), "the conversation's own new project keeps it");
    ax.app
        .file_changes(vec![FileChange::New { revision }], false);
    assert!(!spoken(&ax), "another client's ends it");
    assert!(ax.app.assistant.history.is_empty());
    Ok(())
}

/// The header's state never runs under its buttons: at the column's
/// default width (360 points, near its narrowest) the longest state is cut
/// beside the Dock, Fold and Close buttons, and says itself whole on hover.
#[test]
fn a_long_state_in_the_header_stops_short_of_its_buttons() -> Fallible {
    let mut ax = chat(SMALL, vec![])?;
    ax.key_with(egui::Key::A, shift_command());
    ax.app.assistant.conversation.state = State::Window;
    ax.settle();
    let state = ax.find_prefix(Role::Label, "Waiting for you")?;
    let buttons = ["New chat", "Assistant menu", "Close the assistant"]
        .into_iter()
        .map(|name| ax.find(Role::Button, name))
        .collect::<Result<Vec<_>, _>>()?;
    let first = buttons
        .iter()
        .map(|b| b.rect.left())
        .fold(f32::INFINITY, f32::min);
    assert!(
        state.rect.right() <= first + 0.5,
        "the state {:?} runs under the buttons from {first}:\n{}",
        state.rect,
        ax.dump()
    );
    // Cut, not wrapped: one line, level with the buttons.
    assert!(
        state.rect.height() < buttons[0].rect.height() + 0.5,
        "{:?}",
        state.rect
    );
    // The whole text on hover.
    ax.hover(state.center());
    ax.settle();
    assert!(
        ax.texts
            .iter()
            .any(|t| t == "Waiting for you to answer the window's question"),
        "{:?}",
        ax.texts
    );
    Ok(())
}

/// Known BYO Anthropic and OpenAI models show an explicit approximate USD
/// estimate alongside token counts on the summary card, while Sparksmith
/// Account (which bills in exact EUR credits) never shows USD estimates.
#[test]
fn byo_models_show_usd_estimate_and_sparksmith_account_never_does() -> Fallible {
    let usage = Usage {
        input_tokens: 100_000,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 10_000,
        reasoning_tokens: 0,
    };
    let big_reply = |model: &str| ModelReply {
        model: model.into(),
        content: vec![Part::text("Checked the board.")],
        stop: StopReason::EndTurn,
        usage,
        usage_estimated: false,
        relay_meta: None,
    };

    // 1. BYO Anthropic (Claude Sonnet 4.5): 100k*$3/M + 10k*$15/M = $0.45
    let mut ax = chat(LARGE, vec![])?;
    let anthropic_replies = Arc::new(Mutex::new(VecDeque::from(vec![big_reply(
        "claude-sonnet-4-5",
    )])));
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::anthropic("claude-sonnet-4-5"),
        connect: Arc::new(move || {
            Ok(Box::new(Script(Arc::clone(&anthropic_replies))) as Box<dyn ModelBackend>)
        }),
    });
    send(&mut ax, "Check the board")?;
    ax.until("anthropic turn end", idle)?;
    ax.settle();
    for line in [
        "This turn: 100 k in, 10 k out · ~$0.45 est.",
        "This conversation: 100 k in, 10 k out · ~$0.45 est.",
    ] {
        assert!(ax.texts.iter().any(|t| t == line), "{line}: {:?}", ax.texts);
    }

    // 2. BYO OpenAI (GPT-4.1): 100k*$2/M + 10k*$8/M = $0.28
    let mut ax = chat(LARGE, vec![])?;
    let openai_replies = Arc::new(Mutex::new(VecDeque::from(vec![big_reply("gpt-4.1")])));
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::openai_compatible("gpt-4.1", 128_000),
        connect: Arc::new(move || {
            Ok(Box::new(Script(Arc::clone(&openai_replies))) as Box<dyn ModelBackend>)
        }),
    });
    send(&mut ax, "Check the board")?;
    ax.until("openai turn end", idle)?;
    ax.settle();
    for line in [
        "This turn: 100 k in, 10 k out · ~$0.28 est.",
        "This conversation: 100 k in, 10 k out · ~$0.28 est.",
    ] {
        assert!(ax.texts.iter().any(|t| t == line), "{line}: {:?}", ax.texts);
    }

    // 3. Sparksmith Account: NEVER shows USD, even if the model id is a known Claude/GPT name.
    let mut ax = chat(LARGE, vec![])?;
    let mut acct_profile = ModelProfile::openai_compatible("claude-sonnet-4-5", 128_000);
    acct_profile.provider = sparksmith_assist::model::Provider::SparksmithAccount;
    let acct_replies = Arc::new(Mutex::new(VecDeque::from(vec![big_reply(
        "claude-sonnet-4-5",
    )])));
    ax.app.assistant.model = Some(ChatModel {
        profile: acct_profile,
        connect: Arc::new(move || {
            Ok(Box::new(Script(Arc::clone(&acct_replies))) as Box<dyn ModelBackend>)
        }),
    });
    send(&mut ax, "Check the board")?;
    ax.until("account turn end", idle)?;
    ax.settle();
    for line in [
        "This turn: 100 k in, 10 k out",
        "This conversation: 100 k in, 10 k out",
    ] {
        assert!(ax.texts.iter().any(|t| t == line), "{line}: {:?}", ax.texts);
    }
    assert!(
        !ax.texts
            .iter()
            .any(|t| t.contains("USD") || t.contains('$') || t.contains("est.")),
        "{:?}",
        ax.texts
    );
    Ok(())
}

/// Beta.2 QA BUG-S1-14: the header's dock button drew the "display"
/// sliders glyph (the one Layers and view uses), so it read as settings
/// while it moved the column. Its icon now shows the side it docks to, and
/// that icon is a real master, not the placeholder.
#[test]
fn the_dock_button_shows_the_side_it_docks_to() {
    use crate::assistant::{Dock, dock_button};
    for (dock, to, icon) in [
        (Dock::Right, Dock::Left, "dock_left"),
        (Dock::Left, Dock::Right, "dock_right"),
    ] {
        let (other, shown, _) = dock_button(dock);
        assert_eq!((other, shown), (to, icon));
        assert_ne!(shown, "display", "the sliders glyph means settings");
        let resolved = sparksmith_ui::icon_svg::resolve(shown);
        assert!(!resolved.placeholder, "{shown} has no master");
        assert_eq!(resolved.master, icon);
    }
}

/// Wave 3 Track 2 UI refresh verification:
/// - Clean Idle header (`Assistant · EU Hybrid`, `+` New chat, `…` menu, `×` Close;
///   no duplicate `"Ready"`, no idle mission box, no misleading `"?"` report icon).
/// - Quiet composer balance chip (`€100.00`) opening the `"AI Balance & Usage"` drawer.
/// - Single 6-stage progress rail during a live `build-board` run with subtle active
///   privacy mode badge preserved alongside consistent panel chrome.
#[test]
fn wave3_assistant_header_balance_six_stage_rail_and_privacy_badge() -> Fallible {
    use sparksmith_assist::model::{AiPrivacyMode, Provider};
    use sparksmith_assist::workflow::event::StepRow;

    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = egui::vec2(1280.0, 800.0);
    let mut profile = ModelProfile::openai_compatible("auto", 128_000);
    profile.provider = Provider::SparksmithAccount;
    ax.app.assistant.model = Some(ChatModel {
        profile,
        connect: Arc::new(|| Err("unused".into())),
    });
    ax.key_with(egui::Key::A, shift_command());
    ax.settle();
    ax.app.assistant.active_is_sparksmith = true;
    ax.app.assistant.conversation.state = State::Idle;
    ax.app.assistant.conversation.provider = Some(Provider::SparksmithAccount);
    ax.app.assistant.conversation.ai_privacy_mode = AiPrivacyMode::EuHybrid;
    ax.app.assistant.account_ai = Some(serde_json::from_value(json!({
        "balance_neur": 100_000_000_000_i64,
        "available_neur": 100_000_000_000_i64,
        "month_neur": 1_250_000_000_i64,
        "month_start": 1_765_000_000_u64,
        "allowed": true,
        "search": {
            "few_results": 1,
            "semantic": true,
            "included_per_month": 500,
            "included_remaining": 42
        }
    }))?);
    ax.settle();

    // 1. Idle state: zero duplicate "Ready", zero idle mission box, canonical privacy mode,
    //    no "NL" jargon in the composer chip, and all 4 starter rows visible.
    assert!(
        !ax.texts.iter().any(|t| t == "Ready"),
        "idle header must not draw duplicate 'Ready': {:?}",
        ax.texts
    );
    assert!(
        !ax.texts.iter().any(|t| t.contains("42 NL")),
        "composer chip must not show raw 'NL' jargon: {:?}",
        ax.texts
    );
    assert!(ax.has(Role::Button, "AI privacy mode: EU Hybrid"));
    assert!(ax.has(Role::Button, "New chat"));
    assert!(ax.has(Role::Button, "Assistant menu"));
    assert!(ax.has(Role::Button, "Close the assistant"));
    assert!(!ax.has(Role::Button, "Report an issue with this AI session"));
    for starter in [
        "Build a complete PCB",
        "Floorplan and autoroute this board",
        "Create a part from a datasheet",
        "Import a KiCad project",
    ] {
        assert!(ax.has(Role::Button, starter), "missing starter {starter}");
    }

    // Clicking the quiet balance chip opens the AI Balance & Usage drawer.
    ax.button("€100.00")?;
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "AI Balance & Usage"),
        "balance drawer did not open: {:?}",
        ax.texts
    );
    assert!(
        ax.texts.iter().any(|t| t.contains("42 / 500")),
        "included searches should stay inside AI Balance & Usage drawer: {:?}",
        ax.texts
    );
    ax.button("Close")?;
    ax.settle();

    // 2. Running build-board workflow: 11 steps collapse into 6-stage rail,
    //    and EU Sovereign badge stays clearly visible during the live run.
    ax.app.assistant.conversation.ai_privacy_mode = AiPrivacyMode::EuSovereign;
    ax.app.assistant.conversation.locked_sovereign = true;
    ax.app.assistant.conversation.start_mission_workflow(
        "build-board",
        &[
            StepRow {
                id: "ask".into(),
                title: "Board requirements".into(),
            },
            StepRow {
                id: "inspect_project".into(),
                title: "Inspect project".into(),
            },
            StepRow {
                id: "requirements_and_parts".into(),
                title: "Requirements & parts".into(),
            },
            StepRow {
                id: "schematic_and_erc".into(),
                title: "Schematic & ERC".into(),
            },
            StepRow {
                id: "floorplan_anchor_lock".into(),
                title: "Floorplan & anchor lock".into(),
            },
            StepRow {
                id: "placement_picker".into(),
                title: "3-option placement".into(),
            },
            StepRow {
                id: "autoroute_repair".into(),
                title: "Autoroute & repair".into(),
            },
            StepRow {
                id: "route_report".into(),
                title: "Route report".into(),
            },
            StepRow {
                id: "issues".into(),
                title: "Check issues".into(),
            },
            StepRow {
                id: "visual_critique_fab".into(),
                title: "Visual critique & fab".into(),
            },
            StepRow {
                id: "summary".into(),
                title: "Build board".into(),
            },
        ],
    );
    for done in [
        "ask",
        "inspect_project",
        "requirements_and_parts",
        "schematic_and_erc",
    ] {
        ax.app.assistant.conversation.set_mission_step_done(done);
    }
    ax.app
        .assistant
        .conversation
        .set_mission_step_active("floorplan_anchor_lock");
    ax.app.assistant.conversation.state = State::Running;
    ax.settle();

    assert!(
        ax.texts.iter().any(|t| t == "Stage 3 of 6 · Floorplan"),
        "expected 6-stage progress caption: {:?}",
        ax.texts
    );
    assert!(
        ax.has(Role::Button, "AI privacy mode: EU Sovereign"),
        "privacy badge must stay visible during live runs: {}",
        ax.dump()
    );
    assert!(
        !ax.texts.iter().any(|t| t.contains("EU Sovereign (Locked)")),
        "must not print '(Locked)' text suffix: {:?}",
        ax.texts
    );
    assert!(ax.has(Role::Button, "Assistant menu"));
    assert!(ax.has(Role::Button, "Close the assistant"));

    // Clicking New chat resets back to clean Idle state.
    ax.button("New chat")?;
    ax.settle();
    assert!(ax.app.assistant.conversation.mission_checklist.is_empty());
    assert!(ax.app.assistant.conversation.items.is_empty());
    Ok(())
}

#[test]
fn quick_ask_answers_grounded_with_zero_design_history_or_engine_pollution_even_while_busy()
-> Fallible {
    // Capture the prompt sent to Quick Ask so we prove offline help + project digest were injected.
    struct CapturingQuickAsk {
        replies: Arc<Mutex<VecDeque<ModelReply>>>,
        captured_prompts: Arc<Mutex<Vec<String>>>,
        captured_roles: Arc<Mutex<Vec<Option<sparksmith_assist::model::AgentRole>>>>,
        current_role: Option<sparksmith_assist::model::AgentRole>,
    }

    impl ModelBackend for CapturingQuickAsk {
        fn label(&self) -> String {
            "capturing-quick-ask".into()
        }
        fn set_harness_headers(&mut self, headers: sparksmith_assist::model::HarnessHeaders) {
            self.current_role = headers.agent_role;
        }
        fn send(&mut self, req: &ModelRequest<'_>) -> sparksmith_assist::Result<ModelReply> {
            if let Ok(mut guard) = self.captured_roles.lock() {
                guard.push(self.current_role);
            }
            if let Some(first_user) = req.messages.first()
                && let Some(Part::Text { text, .. }) = first_user.content.first()
                && let Ok(mut guard) = self.captured_prompts.lock()
            {
                guard.push(text.clone());
            }
            self.replies
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .ok_or_else(|| sparksmith_assist::Error::Protocol("script ended".into()))
        }
        fn count_prompt_tokens(
            &mut self,
            _: &ModelRequest<'_>,
        ) -> sparksmith_assist::Result<Option<u64>> {
            Ok(None)
        }
    }

    let replies = Arc::new(Mutex::new(VecDeque::from([
        text("Design turn 1 completed."),
        text("Use `layout.autoroute` after setting the fab profile."),
    ])));
    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let captured_roles = Arc::new(Mutex::new(Vec::new()));

    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = LARGE;
    let r_c = Arc::clone(&replies);
    let p_c = Arc::clone(&captured_prompts);
    let role_c = Arc::clone(&captured_roles);
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::openai_compatible("scripted", 32_768),
        connect: Arc::new(move || {
            Ok(Box::new(CapturingQuickAsk {
                replies: Arc::clone(&r_c),
                captured_prompts: Arc::clone(&p_c),
                captured_roles: Arc::clone(&role_c),
                current_role: None,
            }) as Box<dyn ModelBackend>)
        }),
    });
    ax.settle();

    // 1. Complete one Design turn so Main Design has a real history.
    send(&mut ax, "Inspect the demo board.")?;
    ax.until("design turn finishes", idle)?;
    assert!(!ax.app.assistant.history.is_empty());
    let design_history_before = ax.app.assistant.history.clone();
    let rev_before = ax.app.engine.revision();

    // 2. Even while Design is simulated as Running, Quick Ask must execute cleanly
    //    with zero mutation to Design history or engine.revision().
    ax.app.assistant.conversation.state = State::Running;
    ax.app.assistant.chat_view = crate::assistant::ChatView::QuickAsk;
    ax.app.assistant.quick_ask.composer = "How does autoroute clearance work?".into();
    ax.app.assistant_send_quick_ask(&ax.ctx);
    ax.until("quick ask finishes", |a| {
        !a.app.assistant.quick_ask.running && a.app.assistant.quick_ask_job.is_none()
    })?;

    assert_eq!(ax.app.assistant.quick_ask.entries.len(), 1);
    let entry = &ax.app.assistant.quick_ask.entries[0];
    assert_eq!(entry.error, None);
    assert!(
        entry.answer.contains("layout.autoroute"),
        "unexpected Quick Ask answer: {:?}",
        entry
    );
    assert!(
        !entry.help_topics.is_empty(),
        "Quick Ask must pre-inject offline help hits"
    );

    // Zero pollution invariants!
    assert_eq!(
        ax.app.assistant.history, design_history_before,
        "Quick Ask MUST NEVER mutate active Design thread history"
    );
    assert_eq!(
        ax.app.engine.revision(),
        rev_before,
        "Quick Ask MUST NEVER mutate engine revision"
    );
    let roles = captured_roles.lock().map_err(|_| "lock poisoned")?;
    assert_eq!(
        roles.last().copied().flatten(),
        Some(sparksmith_assist::model::AgentRole::QuickAsk)
    );
    let prompts = captured_prompts.lock().map_err(|_| "lock poisoned")?;
    let last_prompt = prompts.last().map(String::as_str).unwrap_or_default();
    assert!(last_prompt.contains("<offline_help_hits>"));
    assert!(last_prompt.contains("<project_digest read_only=\"true\">"));

    // 3. Multi-thread switching preserves exact history across threads and project switches.
    ax.app.assistant.conversation.state = State::Idle;
    let main_id = ax.app.assistant.threads.active_thread_id().to_owned();
    let t2 = ax.app.assistant.new_thread(Some("Power Supply"));
    assert!(ax.app.assistant.history.is_empty());
    assert!(ax.app.assistant.switch_thread(&main_id));
    assert_eq!(ax.app.assistant.history, design_history_before);
    assert!(ax.app.assistant.delete_thread(&t2));
    Ok(())
}

#[test]
fn universal_attachments_flow_pdf_png_markdown_and_folder_into_turn_and_grant() -> Fallible {
    struct CapturingModel {
        captured_parts: Arc<Mutex<Vec<Part>>>,
    }
    impl ModelBackend for CapturingModel {
        fn label(&self) -> String {
            "capturing-attachments".into()
        }
        fn send(&mut self, req: &ModelRequest<'_>) -> sparksmith_assist::Result<ModelReply> {
            if let Some(last_user) = req.messages.last()
                && let Ok(mut guard) = self.captured_parts.lock()
            {
                guard.extend(last_user.content.clone());
            }
            Ok(text("Received all attachments."))
        }
        fn count_prompt_tokens(
            &mut self,
            _: &ModelRequest<'_>,
        ) -> sparksmith_assist::Result<Option<u64>> {
            Ok(None)
        }
    }

    let dir = tempfile::tempdir()?;
    let pdf = dir.path().join("esp32-s3.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\n")?;
    let png = dir.path().join("schematic.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d")?;
    let md = dir.path().join("spec.md");
    std::fs::write(&md, "# Specs\n- Input 5V USB-C\n")?;
    let folder = dir.path().join("datasheets");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("bom.csv"), "Ref,Val\nU1,ESP32-S3\n")?;

    let captured_parts = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_parts);

    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = LARGE;
    let mut profile = ModelProfile::openai_compatible("scripted-vision", 32_768);
    profile.capabilities.vision = true;
    ax.app.assistant.model = Some(ChatModel {
        profile,
        connect: Arc::new(move || {
            Ok(Box::new(CapturingModel {
                captured_parts: Arc::clone(&cap_clone),
            }) as Box<dyn ModelBackend>)
        }),
    });
    ax.settle();

    // Stage PDF, PNG, Markdown, and Folder attachments (simulating `@` mentions / picker).
    ax.app.assistant.files = vec![pdf.clone(), png.clone(), md.clone(), folder.clone()];
    ax.app.assistant.composer =
        "Review @esp32-s3.pdf @schematic.png @spec.md @datasheets/ please".into();

    // Before sending, chat_grant() already grants the staged files and folder.
    let (grant_before, _) = ax.app.chat_grant()?;
    let canon_folder = std::fs::canonicalize(&folder)?;
    let canon_pdf = std::fs::canonicalize(&pdf)?;
    let canon_png = std::fs::canonicalize(&png)?;
    let canon_md = std::fs::canonicalize(&md)?;
    assert!(grant_before.folders.contains(&canon_folder));
    assert!(grant_before.folders.contains(&canon_pdf));
    assert!(grant_before.folders.contains(&canon_png));
    assert!(grant_before.folders.contains(&canon_md));

    ax.app.assistant_send(&ax.ctx);
    ax.until("attachments turn finishes", idle)?;

    // After sending, workflow_cards.attached() retains them so chat_grant() keeps granting access.
    let (grant_after, _) = ax.app.chat_grant()?;
    assert!(grant_after.folders.contains(&canon_folder));
    assert!(grant_after.folders.contains(&canon_pdf));

    let parts = captured_parts.lock().map_err(|_| "lock poisoned")?;
    let all_text: String = parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("@esp32-s3.pdf (PDF"),
        "missing PDF attachment entry: {all_text}"
    );
    assert!(
        all_text.contains("@schematic.png (Image image/png"),
        "missing PNG attachment entry: {all_text}"
    );
    assert!(
        all_text.contains("# Specs") && all_text.contains("Input 5V USB-C"),
        "missing inline Markdown content: {all_text}"
    );
    assert!(
        all_text.contains("@datasheets/ (Folder") && all_text.contains("bom.csv"),
        "missing attached folder manifest: {all_text}"
    );
    assert!(
        parts.iter().any(|p| matches!(
            p,
            Part::Image { image } if image.media_type == "image/png" && !image.data.is_empty()
        )),
        "expected multimodal Part::Image for attached PNG: {:?}",
        *parts
    );
    Ok(())
}
