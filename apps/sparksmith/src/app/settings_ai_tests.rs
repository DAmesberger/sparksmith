//! Settings › AI, headless: the whole app driven through its
//! accessibility tree at a small and a large window, and the page's
//! saves on their own. No test reaches the system keychain or a network:
//! the page's keyring is [`test_keyring::MEMORY`] and Test connection's
//! request is [`test_keyring::check`] under test.
use super::*;
use crate::app::ax_harness::{Ax, Fallible};
use crate::assistant::State as Chat;
use crate::shell::Workspace;
use egui::accesskit::Role;

const SMALL: egui::Vec2 = egui::vec2(1024.0, 640.0);
const LARGE: egui::Vec2 = egui::vec2(1920.0, 1080.0);

/// What a key pasted in the tests looks like.
const PASTED: &str = "sk-ant-pasted-secret";

/// The app at `size`, settled.
fn app_at(size: egui::Vec2) -> Fallible<Ax> {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.window = size;
    ax.settle();
    Ok(ax)
}

/// The app at `size` with Settings open on the AI page, settled.
fn settings_at(size: egui::Vec2) -> Fallible<Ax> {
    let mut ax = app_at(size)?;
    ax.app
        .settings_window
        .open_section(crate::app::settings_window::SettingsSection::Ai);
    ax.settle();
    Ok(ax)
}

/// Click a category rail page button by label and settle.
fn open_rail_page(ax: &mut Ax, label: &str) -> Fallible {
    ax.button(label)?;
    ax.settle();
    Ok(())
}

/// Point inside the right-hand Settings scroll pane (to the right of the
/// ~210 px category rail) so wheel events scroll page content rather than the
/// rail.
fn right_pane_center(ax: &Ax) -> egui::Pos2 {
    ax.ctx
        .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
        .map_or(egui::pos2(ax.window.x * 0.65, ax.window.y * 0.5), |r| {
            egui::pos2(r.right() - (r.width() * 0.35).max(120.0), r.center().y)
        })
}

/// Scroll the Settings body until the node of `role` named `name` is well
/// inside the window; the node. If not on the current rail page, steps across
/// rail pages automatically (preserving callers like `browser_tree_tests`).
pub(crate) fn scroll_to(
    ax: &mut Ax,
    role: Role,
    name: &str,
) -> Fallible<crate::app::ax_harness::Node> {
    scroll_to_nth(ax, role, name, false)
}

fn find_matching_nodes(ax: &Ax, role: Role, name: &str) -> Vec<crate::app::ax_harness::Node> {
    let mut all: Vec<_> = ax.all(role, name).into_iter().cloned().collect();
    if all.is_empty() && role == Role::CheckBox {
        all = ax.all(Role::Switch, name).into_iter().cloned().collect();
    }
    all
}

/// [`scroll_to`] the last node of that name (a form's Save below
/// Connection's).
fn scroll_to_nth(
    ax: &mut Ax,
    role: Role,
    name: &str,
    last: bool,
) -> Fallible<crate::app::ax_harness::Node> {
    if find_matching_nodes(ax, role, name).is_empty() {
        for page in crate::app::settings_window::SettingsPage::ALL {
            ax.app.settings_window.set_page(page);
            ax.settle();
            if !find_matching_nodes(ax, role, name).is_empty() {
                break;
            }
        }
    }
    for _ in 0..240 {
        let all = find_matching_nodes(ax, role, name);
        let node = if last { all.last() } else { all.first() }
            .cloned()
            .ok_or_else(|| format!("no {role:?} {name:?} in:\n{}", ax.dump()))?;
        let (top_bound, bottom_bound) = ax
            .ctx
            .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
            .map_or((70.0, ax.window.y - 90.0), |r| {
                (r.top() + 92.0, r.bottom() - 28.0)
            });
        if node.rect.top() > top_bound && node.rect.bottom() < bottom_bound {
            return Ok(node);
        }
        let down = node.rect.bottom() >= bottom_bound;
        let at = right_pane_center(ax);
        ax.frame(vec![
            egui::Event::PointerMoved(at),
            egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, if down { -40.0 } else { 40.0 }),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ]);
        ax.settle();
    }
    Err(format!("{name:?} never came into view").into())
}

/// Scroll down until `text` is painted, as a person scrolls to read a
/// status line under a form's buttons (egui paints only what the scroll
/// area shows). Fails, listing what is painted, if it never shows.
fn scroll_to_text(ax: &mut Ax, text: &str) -> Fallible {
    for _ in 0..60 {
        if ax.texts.iter().any(|t| t == text) {
            return Ok(());
        }
        let at = right_pane_center(ax);
        ax.frame(vec![
            egui::Event::PointerMoved(at),
            egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -40.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ]);
        ax.settle();
    }
    Err(format!("{text:?} never came into view: {:?}", ax.texts).into())
}

/// Scroll to the button `name` and click it.
fn press(ax: &mut Ax, name: &str) -> Fallible {
    let node = scroll_to(ax, Role::Button, name)?;
    if node.disabled {
        return Err(format!("{name:?} is disabled:\n{}", ax.dump()).into());
    }
    ax.click_at(node.center());
    Ok(())
}

/// Open the folded section `title` (its caption as written).
fn unfold(ax: &mut Ax, title: &str) -> Fallible {
    let node = scroll_to(ax, Role::DisclosureTriangle, title)?;
    if node.toggled != Some(true) {
        ax.click_at(node.center());
    }
    Ok(())
}

fn page(ax: &mut Ax) -> Fallible<&mut State> {
    ax.app
        .settings_window
        .ai
        .state
        .as_mut()
        .ok_or_else(|| "the page was not read".into())
}

fn key_focused(ax: &Ax) -> bool {
    ax.ctx.memory(|m| m.has_focus(key_field_id()))
}

/// Every Connection button shown lies inside the Settings card, so none is
/// cut off or unreachable at a small window.
fn buttons_inside_card(ax: &Ax) -> Fallible {
    let card = ax
        .ctx
        .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
        .ok_or("no Settings card")?;
    for name in [
        "Paste",
        "Show",
        "Hide",
        "Replace",
        "Remove",
        "Test connection",
        "Save",
        "Keep the stored key",
    ] {
        for node in ax.all(Role::Button, name) {
            assert!(
                node.rect.right() <= card.right() + 0.5 && node.rect.left() >= card.left() - 0.5,
                "{name} at {:?} leaves the card {card:?}",
                node.rect
            );
        }
    }
    Ok(())
}

fn keychain_has(base: &str) -> bool {
    test_keyring::KEYS.with(|k| k.borrow().contains_key(base))
}

/// The first screen is Connection + Behaviour; everything secondary is
/// folded, and no jargon shows. Opened, the folded parts and Plugins page
/// are all there.
#[test]
fn the_first_screen_is_connection_and_the_rest_is_folded() -> Fallible {
    for size in [SMALL, LARGE] {
        let mut ax = settings_at(size)?;
        for caption in ["AI", "Connection", "Provider"] {
            assert!(
                ax.texts.iter().any(|t| t == caption),
                "{caption} at {size:?}: {:?}",
                ax.texts
            );
        }
        scroll_to(&mut ax, Role::Label, "Provider")?;
        scroll_to_text(&mut ax, "Behaviour")?;
        scroll_to(&mut ax, Role::Label, "Provider")?;
        assert!(ax.texts.iter().any(|t| t == "Anthropic"), "{:?}", ax.texts);
        assert!(ax.has(Role::PasswordInput, "API key"), "{}", ax.dump());
        for button in ["Paste", "Show", "Test connection", "Save"] {
            assert!(ax.has(Role::Button, button), "{button}:\n{}", ax.dump());
        }
        // Nothing to save or test before a key is pasted, and it says why.
        assert!(ax.find(Role::Button, "Save")?.disabled);
        assert!(ax.find(Role::Button, "Test connection")?.disabled);
        // The model starts from the shipped default.
        let state = page(&mut ax)?;
        let default = state
            .library
            .as_ref()
            .map(|l| l.default_model.clone())
            .map_err(Clone::clone)?;
        let quick = state.quick.as_ref().ok_or("Connection's form")?;
        assert_eq!(quick.draft.model, default);
        // Folded: none of Advanced's, the permissions' or the limits' rows,
        // and no word of jargon on the screen.
        for hidden in ["Edit the design", "Limit model runs", "Add a model"] {
            assert!(!ax.has(Role::Label, hidden), "{hidden} shows at {size:?}");
        }
        for word in [
            "endpoint", "Endpoint", "preset", "ACP", "Base URL", "base URL",
        ] {
            assert!(
                !ax.texts.iter().any(|t| t.contains(word)),
                "{word:?} shows at {size:?}: {:?}",
                ax.texts
            );
        }
        // Opened, each folded part is there.
        unfold(&mut ax, "Permissions")?;
        for label in [
            "Edit the design",
            "Read or write files",
            "Publish to a library",
            "Move my view",
        ] {
            assert!(ax.has(Role::Label, label), "{label} at {size:?}");
        }
        assert!(ax.texts.iter().any(|t| t == "Always allow"));
        assert!(ax.texts.iter().any(|t| t == "Ask every time"));
        assert!(!ax.has(Role::Label, "Edits") && !ax.has(Role::Label, "Calls"));
        // Model runs are not limited by default; turned on, the limits
        // start from the shipped values (45 minutes, Q7) and are kept.
        unfold(&mut ax, "Run limits")?;
        let check = scroll_to(&mut ax, Role::Switch, "Limit model runs")?;
        assert_eq!(check.toggled, Some(false));
        ax.click_at(check.center());
        ax.settle();
        assert!(ax.has(Role::Label, "Model requests"), "{}", ax.dump());
        let saved = stored::read(&stored::user_file(&ax.dir.path().join("config")))?;
        assert_eq!(saved.limits.map(|l| l.minutes), Some(45));
        unfold(&mut ax, "Profiles")?;
        scroll_to_nth(&mut ax, Role::Button, "Copy to edit", true)?;
        assert!(ax.texts.iter().any(|t| t.starts_with("default · built in")));

        // Plugins live on their own category rail page.
        open_rail_page(&mut ax, "Plugins")?;
        scroll_to(&mut ax, Role::Label, "Content kept")?;
        assert!(
            ax.texts
                .iter()
                .any(|t| { t.starts_with("Part design v") || t == "part-design" }),
            "{:?}",
            ax.texts
        );
        for (text, rect) in &ax.seen {
            assert!(
                rect.right() <= size.x + 0.5,
                "{text:?} runs off the window at {size:?}: {rect:?}"
            );
        }
        // No prices in the product.
        assert!(
            !ax.texts
                .iter()
                .any(|t| t.contains('$') || t.contains("USD") || t.contains("Cost"))
        );
    }
    Ok(())
}

/// The first run, by clicking: the chat says no model is connected and
/// offers one button; it opens Connection with the key field focused;
/// Paste puts the key in, masked; Test connection answers; Save keeps the
/// key in the keychain only, and the chat is ready.
#[test]
fn the_first_run_connects_a_model_from_the_chat() -> Fallible {
    for size in [SMALL, LARGE] {
        test_keyring::KEYS.with(|k| k.borrow_mut().clear());
        let mut ax = app_at(size)?;
        let ctx = ax.ctx.clone();
        ax.app.toggle_assistant(&ctx);
        ax.settle();
        assert!(
            matches!(&ax.app.assistant.conversation.state, Chat::NotSetUp(why) if why == NOT_CONNECTED),
            "{:?}",
            ax.app.assistant.conversation.state
        );
        assert!(ax.texts.iter().any(|t| t == "No model connected"));
        assert!(
            !ax.texts.iter().any(|t| t.contains("ANTHROPIC_API_KEY")),
            "no variable names in the chat"
        );
        ax.button(crate::assistant::CONNECT)?;
        ax.settle();
        assert!(ax.app.settings_window.is_open());
        // Connection is in view, its key field focused.
        let field = ax.find(Role::PasswordInput, "API key")?;
        assert!(
            field.rect.top() > 0.0 && field.rect.bottom() < size.y,
            "the key field is in view at {size:?}: {:?}",
            field.rect
        );
        assert!(key_focused(&ax), "the key field has the keyboard");
        buttons_inside_card(&ax)?;
        // Paste: the clipboard's text arrives as a paste into the field.
        ax.button("Paste")?;
        assert!(key_focused(&ax), "Paste keeps the keyboard on the field");
        ax.frame(vec![egui::Event::Paste(PASTED.into())]);
        ax.settle();
        assert_eq!(
            page(&mut ax)?.quick.as_ref().map(|q| q.key.as_str()),
            Some(PASTED)
        );
        assert!(
            !ax.texts.iter().any(|t| t.contains(PASTED)),
            "the key is masked"
        );
        // Show shows it while typing; Hide masks it again.
        ax.button("Show")?;
        assert!(ax.texts.iter().any(|t| t.contains(PASTED)));
        ax.button("Hide")?;
        assert!(!ax.texts.iter().any(|t| t.contains(PASTED)));
        // Test connection: one short request, off the UI thread.
        press(&mut ax, "Test connection")?;
        let model = page(&mut ax)?
            .quick
            .as_ref()
            .map(|q| q.draft.model.clone())
            .unwrap_or_default();
        let passed = format!("Connected: {model} answered.");
        ax.until("the test's answer", |ax| ax.texts.contains(&passed))?;
        let config = ax.dir.path().join("config");
        assert!(
            !stored::user_file(&config).exists(),
            "nothing is written before Save"
        );
        press(&mut ax, "Save")?;
        let text = std::fs::read_to_string(stored::user_file(&config))?;
        assert!(!text.contains(PASTED), "no key in the file: {text}");
        let saved = stored::read(&stored::user_file(&config))?;
        assert_eq!(saved.connection.as_deref(), Some("Anthropic"));
        assert!(keychain_has("https://api.anthropic.com"));
        assert!(ax.texts.iter().any(|t| t == STORED), "{:?}", ax.texts);
        assert!(!ax.has(Role::PasswordInput, "API key"), "the key is gone");
        buttons_inside_card(&ax)?;
        assert_eq!(
            page(&mut ax)?.quick.as_ref().map(|q| q.key.as_str()),
            Some("")
        );
        // The chat is ready, without its button.
        ax.settle();
        assert_eq!(ax.app.assistant.conversation.state, Chat::Idle);
        assert!(!ax.has(Role::Button, crate::assistant::CONNECT));
    }
    Ok(())
}

/// A stored key: Replace shows the field again (Keep the stored key goes
/// back), a new key replaces it, and Remove takes it out of the keychain;
/// the chat is then not connected again.
#[test]
fn a_stored_key_is_replaced_and_removed() -> Fallible {
    for size in [SMALL, LARGE] {
        test_keyring::KEYS.with(|k| k.borrow_mut().clear());
        let mut ax = app_at(size)?;
        let config = ax.dir.path().join("config");
        // Connected before: Anthropic with its key in the keychain.
        let shipped = Shipped::locate()?;
        let mut anthropic = shipped
            .endpoint_presets
            .iter()
            .find(|p| p.endpoint.provider == Wire::Anthropic)
            .map(|p| p.endpoint.clone())
            .ok_or("an Anthropic choice")?;
        anthropic.model = "a-model".into();
        stored::write(
            &stored::user_file(&config),
            &AssistSettings {
                endpoints: vec![anthropic],
                connection: Some("Anthropic".into()),
                ..AssistSettings::default()
            },
        )?;
        test_keyring::KEYS.with(|k| {
            k.borrow_mut()
                .insert("https://api.anthropic.com".into(), "stored".into())
        });
        let ctx = ax.ctx.clone();
        ax.app.toggle_assistant(&ctx);
        ax.settle();
        assert_eq!(ax.app.assistant.conversation.state, Chat::Idle);
        ax.app
            .settings_window
            .open_section(crate::app::settings_window::SettingsSection::Ai);
        ax.settle();
        scroll_to(&mut ax, Role::Button, "Replace")?;
        assert!(ax.texts.iter().any(|t| t == STORED));
        assert!(ax.find(Role::Button, "Save")?.disabled, "nothing to save");
        // The status line under the form's buttons: egui paints only what
        // the scroll area shows, and where Replace lands depends on the
        // sections above, so bring the buttons into view first.
        scroll_to(&mut ax, Role::Button, "Test connection")?;
        scroll_to_text(&mut ax, "Set: the chat uses a-model.")?;
        // Replace, then Keep the stored key: back as it was.
        press(&mut ax, "Replace")?;
        assert!(ax.has(Role::PasswordInput, "API key"));
        assert!(key_focused(&ax));
        buttons_inside_card(&ax)?;
        press(&mut ax, "Keep the stored key")?;
        buttons_inside_card(&ax)?;
        assert!(!ax.has(Role::PasswordInput, "API key"));
        // Replace with a new key and save.
        press(&mut ax, "Replace")?;
        ax.frame(vec![egui::Event::Paste(PASTED.into())]);
        ax.settle();
        press(&mut ax, "Save")?;
        assert!(keychain_has("https://api.anthropic.com"));
        assert!(!ax.has(Role::PasswordInput, "API key"));
        let text = std::fs::read_to_string(stored::user_file(&config))?;
        assert!(!text.contains(PASTED), "{text}");
        // Remove: out of the keychain, the field back, the chat not
        // connected.
        press(&mut ax, "Remove")?;
        assert!(!keychain_has("https://api.anthropic.com"));
        assert!(ax.has(Role::PasswordInput, "API key"), "{}", ax.dump());
        ax.settle();
        assert!(
            matches!(ax.app.assistant.conversation.state, Chat::NotSetUp(_)),
            "{:?}",
            ax.app.assistant.conversation.state
        );
    }
    Ok(())
}

/// External agents live under Network & advanced (moved out of primary AI
/// setup until runnable in chat): one click selects Claude Code with no
/// command, arguments, or key on screen.
#[test]
fn an_agent_is_chosen_in_one_click() -> Fallible {
    let mut ax = settings_at(LARGE)?;
    open_rail_page(&mut ax, "Network & advanced")?;
    assert!(!ax.has(Role::PasswordInput, "API key"));
    for hidden in ["Command", "Arguments", "Environment", "Model"] {
        assert!(!ax.has(Role::Label, hidden), "{hidden} shows");
    }
    press(&mut ax, "Use Claude Code")?;
    let saved = stored::read(&stored::user_file(&ax.dir.path().join("config")))?;
    assert_eq!(saved.connection.as_deref(), Some("Claude Code"));
    assert_eq!(saved.agents.len(), 1);
    assert!(ax.find(Role::Button, "Use Claude Code")?.disabled);
    Ok(())
}

/// A model server on this computer asks for its address and no key, and
/// a server the person moved (LM Studio's port) is still that choice.
#[test]
fn a_local_server_asks_for_its_address_and_no_key() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let state = page.state();
    let settings = state.settings.clone()?;
    let shipped = Shipped::locate()?;
    let index = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback()))
        .ok_or("a local choice")?;
    let quick = Quick::open(
        Choice::Model(index),
        state,
        &settings,
        &shipped,
        test_keyring::MEMORY,
    );
    assert!(quick.local());
    let mut moved = quick.draft.clone();
    moved.base_url = "http://127.0.0.1:1234/v1".into();
    moved.model = "m".into();
    let saved = AssistSettings {
        endpoints: vec![moved],
        connection: Some(quick.draft.name.clone()),
        ..AssistSettings::default()
    };
    assert!(state.commit(saved.clone()));
    let read = Quick::read(state, &saved, &shipped, test_keyring::MEMORY, false, None);
    assert_eq!(read.choice, Choice::Model(index));
    // Ready without a key: the server is on this computer.
    assert_eq!(readiness(&saved, test_keyring::MEMORY), Ok(()));
    Ok(())
}

/// Adding a connection under Network & advanced by clicking: the form opens
/// with the choice's values, a typed key is masked, Save writes the connection
/// (never the key) and the key goes to the keychain only.
#[test]
fn a_connection_is_added_under_advanced_and_its_key_kept_out_of_files() -> Fallible {
    test_keyring::KEYS.with(|k| k.borrow_mut().clear());
    for size in [LARGE, SMALL] {
        let mut ax = settings_at(size)?;
        let config = ax.dir.path().join("config");
        open_rail_page(&mut ax, "Network & advanced")?;
        let row = scroll_to(&mut ax, Role::Label, "Add a model")?;
        let card = ax
            .ctx
            .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
            .ok_or("no Settings card")?;
        ax.click_at(egui::pos2(card.right() - 100.0, row.center().y));
        let preset = [
            Role::Button,
            Role::ListBoxOption,
            Role::MenuItem,
            Role::Label,
        ]
        .into_iter()
        .find_map(|role| {
            ax.all_prefix(role, "A model on this computer")
                .last()
                .map(|n| (*n).clone())
        })
        .ok_or_else(|| format!("no choice in:\n{}", ax.dump()))?;
        ax.click_at(preset.center());
        assert!(
            ax.texts.iter().any(|t| t == "NEW MODEL CONNECTION"),
            "{:?}",
            ax.texts
        );
        let local = config.join("assist").join("settings.json");
        assert!(!local.exists(), "nothing is written before Save");
        let state = page(&mut ax)?;
        let Some(Editing::Endpoint(edit)) = &mut state.editing else {
            return Err("the connection form".into());
        };
        edit.draft.model = "qwen3.8:27b".into();
        edit.key = "sk-typed-secret".into();
        ax.settle();
        assert!(
            !ax.texts.iter().any(|t| t.contains("sk-typed-secret")),
            "the key field is masked"
        );
        let harness = scroll_to(&mut ax, Role::TextInput, "Harness profile")?;
        ax.click_at(harness.center());
        ax.type_text("compact");
        // The form's Save, below Connection's.
        let save = scroll_to_nth(&mut ax, Role::Button, "Save", true)?;
        ax.click_at(save.center());
        let text = std::fs::read_to_string(&local)?;
        let settings = sparksmith_assist::settings::read(&local)?;
        let saved = settings.run_endpoint().ok_or("missing saved connection")?;
        assert_eq!(
            saved.model_profile()?.harness_profile.as_deref(),
            Some("compact")
        );
        assert!(text.contains("qwen3.8:27b"), "{text}");
        assert!(!text.contains("sk-typed"), "no key in the file: {text}");
        assert!(
            keychain_has("http://localhost:11434/v1"),
            "the key went to the keychain"
        );
        assert!(
            ax.texts
                .iter()
                .any(|t| t.starts_with("Local model — qwen3.8:27b")),
            "{:?}",
            ax.texts
        );
        test_keyring::KEYS.with(|k| k.borrow_mut().clear());
    }
    Ok(())
}

/// A page read once over `config`, as the window shows it.
fn read_page(config: &std::path::Path) -> AiPage {
    let mut page = AiPage::at(config.to_path_buf());
    let _ = page.state();
    page
}

fn local_draft() -> Fallible<EndpointSetting> {
    let shipped = Shipped::locate()?;
    let mut draft = shipped
        .endpoint_presets
        .iter()
        .find(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback()))
        .map(|p| p.endpoint.clone())
        .ok_or("a local choice")?;
    draft.model = "m".into();
    Ok(draft)
}

/// A key for plain HTTP to another computer is refused before it is
/// stored, leaves the form at once and is named nowhere; the endpoint is
/// not saved either.
#[test]
fn a_key_for_plain_http_to_another_computer_is_refused_and_never_kept() -> Fallible {
    test_keyring::KEYS.with(|k| k.borrow_mut().clear());
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let keyring = page.keyring;
    let state = page.state();
    let settings = state.settings.clone()?;
    let mut draft = local_draft()?;
    draft.base_url = "http://192.168.1.20:11434/v1".into();
    let mut edit = EndpointEdit {
        at: None,
        draft,
        key: "sk-typed".into(),
        stored: false,
    };
    assert!(!save_endpoint(state, &settings, keyring, &mut edit, true));
    assert!(edit.key.is_empty(), "the key leaves the form");
    let why = state.refusal.clone().unwrap_or_default();
    assert!(
        why.contains("plain HTTP") && !why.contains("sk-typed"),
        "{why}"
    );
    assert!(!stored::user_file(dir.path()).exists(), "nothing saved");
    assert!(test_keyring::KEYS.with(|k| k.borrow().is_empty()));
    // Without a key, a server on another computer is fine.
    assert!(save_endpoint(state, &settings, keyring, &mut edit, true));
    Ok(())
}

/// An agent is configuration only: saved with its arguments; a variable
/// that would carry a key is refused, naming it.
#[test]
fn an_agent_is_saved_and_a_key_variable_refused() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let state = page.state();
    let settings = state.settings.clone()?;
    let shipped = Shipped::locate()?;
    let preset = shipped
        .agent_presets
        .iter()
        .find(|p| !p.agent.args.is_empty())
        .ok_or("a preset with arguments")?;
    let mut edit = agent_edit(None, preset.agent.clone());
    edit.env = "OPENAI_API_KEY=sk-x".into();
    assert!(!save_agent(state, &settings, &mut edit));
    let why = state.refusal.clone().unwrap_or_default();
    assert!(why.contains("OPENAI_API_KEY"), "{why}");
    assert!(!stored::user_file(dir.path()).exists());
    edit.env = "OLLAMA_HOST=127.0.0.1".into();
    assert!(save_agent(state, &settings, &mut edit));
    let saved = stored::read(&stored::user_file(dir.path()))?;
    assert_eq!(saved.agents.len(), 1);
    assert_eq!(saved.agents[0].args, preset.agent.args);
    Ok(())
}

/// Limits the person sets are kept and checked; permissions left alone
/// stay unset, so a changed shipped default reaches everyone.
#[test]
fn limits_are_kept_and_checked_and_permissions_unset_stay_shipped() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let state = page.state();
    let settings = state.settings.clone()?;
    let shipped = Shipped::locate()?;
    let mut next = settings.clone();
    let mut limits = shipped.limits_start;
    limits.minutes = 90;
    next.limits = Some(limits);
    assert!(state.commit(next));
    let saved = stored::read(&stored::user_file(dir.path()))?;
    assert_eq!(saved.limits.map(|l| l.minutes), Some(90));
    assert_eq!(saved.permissions, None);
    // A limit out of bounds is refused and nothing changes.
    let mut over = saved.clone();
    limits.minutes = 0;
    over.limits = Some(limits);
    assert!(!state.commit(over));
    assert!(
        state
            .refusal
            .as_deref()
            .is_some_and(|w| w.contains("minutes"))
    );
    assert_eq!(stored::read(&stored::user_file(dir.path()))?, saved);
    Ok(())
}

/// Copy to edit by clicking: the built-in profile becomes the person's
/// file, opened as text; a broken text is refused on save.
#[test]
fn a_built_in_profile_is_copied_to_edit_and_checked_on_save() -> Fallible {
    let mut ax = settings_at(LARGE)?;
    unfold(&mut ax, "Profiles")?;
    let copy = scroll_to(&mut ax, Role::Button, "Copy to edit")?;
    ax.click_at(copy.center());
    let folder = ax.dir.path().join("config").join("assist-profiles");
    let state = page(&mut ax)?;
    let (name, _) = state.profile.clone().ok_or("the profile editor")?;
    assert!(folder.join(format!("{name}.json")).exists());
    if let Some((_, text)) = &mut state.profile {
        *text = "{".into();
    }
    ax.settle();
    assert!(
        ax.texts
            .iter()
            .any(|t| t == &format!("PROFILE {}", name.to_uppercase()))
    );
    let save = scroll_to_nth(&mut ax, Role::Button, "Save", true)?;
    ax.click_at(save.center());
    let state = page(&mut ax)?;
    assert!(state.profile.is_some(), "the editor stays open");
    assert!(
        state
            .refusal
            .as_deref()
            .is_some_and(|w| w.contains("run profile"))
    );
    Ok(())
}

#[test]
fn only_the_last_owner_of_a_normalized_endpoint_releases_its_key() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let ring = page.keyring;
    let state = page.state();
    let mut settings = state.settings.clone()?;
    let mut a = local_draft()?;
    a.base_url = "https://shared.example/v1/".into();
    let mut b = a.clone();
    b.name = "Second model".into();
    b.base_url = "https://shared.example/v1".into();
    let old = b.endpoint()?;
    (ring.store)(&old, &Secret::new("fixture-key").ok_or("missing key")?)?;
    settings.endpoints = vec![a, b.clone()];
    assert!(state.commit(settings.clone()));
    assert!(remove_endpoint(state, &settings, ring, 0));
    assert!(ring.has(&old));
    let settings = state.settings.clone()?;
    b.base_url = "https://changed.example/v1".into();
    let mut edit = EndpointEdit {
        at: Some(0),
        draft: b,
        key: String::new(),
        stored: false,
    };
    assert!(save_endpoint(state, &settings, ring, &mut edit, false));
    assert!(!ring.has(&old));
    Ok(())
}

#[test]
fn orphan_key_cleanup_failure_names_the_saved_change_and_address() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let ring = Keyring {
        delete: |_| Err("keychain is locked".into()),
        ..page.keyring
    };
    let state = page.state();
    let mut settings = state.settings.clone()?;
    let draft = local_draft()?;
    let url = draft.endpoint()?;
    settings.endpoints = vec![draft];
    assert!(state.commit(settings.clone()));
    assert!(remove_endpoint(state, &settings, ring, 0));
    let why = state.refusal.as_deref().ok_or("missing cleanup failure")?;
    assert!(
        why.contains("saved") && why.contains(url.base()) && why.contains("locked"),
        "{why}"
    );
    assert!(
        stored::read(&stored::user_file(dir.path()))?
            .endpoints
            .is_empty()
    );
    Ok(())
}

#[test]
fn after_a_keychain_refusal_save_retries_the_saved_connection() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut page = read_page(dir.path());
    let ring = page.keyring;
    let locked = Keyring {
        store: |_, _| Err("locked".into()),
        ..ring
    };
    let state = page.state();
    let settings = state.settings.clone()?;
    let mut draft = local_draft()?;
    draft.base_url = "https://retry.example/v1".into();
    let endpoint = draft.endpoint()?;
    let mut edit = EndpointEdit {
        at: None,
        draft: draft.clone(),
        stored: false,
        key: "inert-retry".into(),
    };
    assert!(!save_endpoint(state, &settings, locked, &mut edit, true));
    let saved = stored::read(&stored::user_file(dir.path()))?;
    assert_eq!(saved.connection.as_deref(), Some(draft.name.as_str()));
    assert_eq!(saved.endpoints, [draft.clone()]);
    assert_eq!(state.settings.as_ref().ok(), Some(&saved));
    assert_eq!(edit.at, Some(0));
    assert_eq!(edit.key, "inert-retry");
    assert!(!edit.stored && !ring.has(&endpoint));
    assert!(
        state
            .refusal
            .as_deref()
            .is_some_and(|why| why.contains("saved") && why.contains("key"))
    );
    assert!(save_endpoint(state, &saved, ring, &mut edit, true));
    assert!(edit.key.is_empty() && ring.has(&endpoint));
    assert_eq!(
        stored::read(&stored::user_file(dir.path()))?.endpoints,
        [draft]
    );
    Ok(())
}

/// A model server on another computer of the local network, over plain
/// HTTP (an LLM server on a workstation): Connection asks for no key, says
/// the connection is unencrypted, tests and saves it, and the chat is
/// ready without a key. A key for it is still refused
/// (`a_key_for_plain_http_to_another_computer_is_refused_and_never_kept`).
#[test]
fn a_server_on_the_local_network_over_plain_http_takes_no_key_and_says_it_is_unencrypted()
-> Fallible {
    test_keyring::KEYS.with(|k| k.borrow_mut().clear());
    let mut ax = settings_at(LARGE)?;
    let shipped = Shipped::locate()?;
    let index = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback()))
        .ok_or("a local choice")?;
    let keyring = ax.app.settings_window.ai.keyring();
    let state = page(&mut ax)?;
    let settings = state.settings.clone()?;
    let mut quick = Quick::open(Choice::Model(index), state, &settings, &shipped, keyring);
    quick.draft.base_url = "http://192.168.1.20:8000/v1".into();
    quick.draft.model = "m".into();
    state.quick = Some(quick);
    ax.settle();
    assert!(!ax.has(Role::PasswordInput, "API key"), "{}", ax.dump());
    assert!(ax.texts.iter().any(|t| t == UNENCRYPTED), "{:?}", ax.texts);
    let test = scroll_to(&mut ax, Role::Button, "Test connection")?;
    assert!(!test.disabled, "Test needs no key here");
    press(&mut ax, "Save")?;
    ax.settle();
    let saved = stored::read(&stored::user_file(&ax.dir.path().join("config")))?;
    assert_eq!(
        saved.run_endpoint().map(|e| e.base_url.as_str()),
        Some("http://192.168.1.20:8000/v1")
    );
    assert_eq!(readiness(&saved, test_keyring::MEMORY), Ok(()));
    assert!(
        test_keyring::KEYS.with(|k| k.borrow().is_empty()),
        "no key kept"
    );
    Ok(())
}

/// The shipped datasheet workflow in `shipped`, and the person's copy of
/// it at `version` in `user`.
fn shipped_and_copy(
    shipped: &std::path::Path,
    user: &std::path::Path,
    version: &str,
) -> Fallible<std::path::PathBuf> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/automation/tests/fixtures/workflows/test-step-runner");
    for (root, edit) in [(shipped, None), (user, Some(version))] {
        let to = root.join("test-step-runner");
        std::fs::create_dir_all(&to)?;
        for name in ["workflow.json", "method.md"] {
            let text = std::fs::read_to_string(from.join(name))?;
            let text = match edit {
                Some(v) if name == "workflow.json" => text.replace("\"1.2\"", &format!("\"{v}\"")),
                _ => text,
            };
            std::fs::write(to.join(name), text)?;
        }
    }
    Ok(user.join("test-step-runner"))
}

/// Settings › Plugins names the person's copy of a shipped workflow either
/// way: one not newer as not used, beside the shipped one that runs; a
/// newer one as theirs, in place of the shipped version.
#[test]
fn a_persons_copy_of_a_shipped_workflow_is_named_in_the_list() -> Fallible {
    let temp = tempfile::tempdir()?;
    let (shipped, user) = (temp.path().join("shipped"), temp.path().join("user"));
    let copy = shipped_and_copy(&shipped, &user, "1.1")?;
    let listed = load::list(Some(&shipped), Some(&user), &HostCatalog);
    let (title, status, notes) = plugins_page::row(listed.first().ok_or("none listed")?);
    assert!(title.ends_with(" v1.2"), "{title}");
    assert_eq!(status, "Shipped · available");
    // Said in full, never cut to fit the status.
    assert_eq!(
        notes,
        [format!(
            "Your copy in {} is version 1.1, not newer than the shipped 1.2: the shipped one runs.",
            copy.display()
        )]
    );
    shipped_and_copy(&shipped, &user, "1.3")?;
    let listed = load::list(Some(&shipped), Some(&user), &HostCatalog);
    let (title, status, notes) = plugins_page::row(listed.first().ok_or("none listed")?);
    assert!(title.ends_with(" v1.3"), "{title}");
    assert_eq!(status, "Yours, in place of the shipped 1.2 · available");
    assert_eq!(notes, [format!("From {}", copy.display())]);
    Ok(())
}

/// Settings › Plugins, by clicking: each plugin's limits start at the
/// defaults; a step limit typed is saved for that plugin at once, by its
/// id, and is what its next run reads; one out of range says the bounds in
/// words and is not saved. A workflow that is not a plugin has no limits.
#[test]
fn a_plugins_limits_are_set_in_settings_and_out_of_range_is_refused() -> Fallible {
    let mut ax = settings_at(LARGE)?;
    open_rail_page(&mut ax, "Plugins")?;
    let file = stored::user_file(&ax.dir.path().join("config"));
    // Shipped, by id: datasheet-to-body (steps, no module), kicad-import,
    // part-design.
    assert!(
        ax.texts.iter().any(|t| t.starts_with("Datasheet")),
        "{:?}",
        ax.texts
    );
    assert_eq!(ax.all(Role::TextInput, "Steps").len(), 2, "{}", ax.dump());
    assert_eq!(ax.all(Role::TextInput, "Content kept").len(), 2);
    assert!(stored::read(&file)?.plugins.is_empty(), "the defaults");

    let steps = scroll_to(&mut ax, Role::TextInput, "Steps")?;
    ax.click_at(steps.center());
    ax.command_key(egui::Key::A);
    ax.type_text("2500");
    ax.settle();
    let saved = stored::read(&file)?;
    assert_eq!(saved.plugin_limits("kicad-import").steps, 2_500);
    assert_eq!(
        saved.plugin_limits("part-design"),
        sparksmith_assist::settings::PluginLimits::default()
    );
    assert_eq!(saved.plugins.len(), 1, "{:?}", saved.plugins);

    ax.command_key(egui::Key::A);
    ax.type_text("50");
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "Enter 100 to 1000000"),
        "{:?}",
        ax.texts
            .iter()
            .filter(|t| t.contains("Enter") || t.contains("100"))
            .collect::<Vec<_>>()
    );
    assert_eq!(stored::read(&file)?, saved, "out of range is not saved");
    Ok(())
}

/// Test connection reads the context size where the server reports it
/// (the stand-in's [`test_keyring::REPORTS`]; no network). A new
/// connection takes the server's value, saying where it came from; a saved
/// one's value is never replaced without the person's Use; one declared
/// above what the server reports is warned of; and a server that reports
/// nothing leaves the value as it is, saying so.
#[test]
fn test_connection_fills_the_context_the_server_reports() -> Fallible {
    use sparksmith_assist::model::context::{Reported, Source};
    const MODEL: &str = "qwen-context-test";
    let report = |tokens: Option<u64>| {
        test_keyring::report(
            MODEL,
            tokens.map(|tokens| Reported {
                tokens,
                source: Source::Vllm,
            }),
        );
    };
    let mut ax = settings_at(LARGE)?;
    let config = ax.dir.path().join("config");
    let shipped = Shipped::locate()?;
    let local = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback()))
        .ok_or("a local choice")?;
    let preset = shipped.endpoint_presets[local]
        .endpoint
        .capabilities
        .as_ref()
        .map(|c| c.context_tokens)
        .ok_or("the local choice declares its context")?;
    assert_ne!(preset, 262_144);
    {
        let state = page(&mut ax)?;
        let settings = state.settings.clone()?;
        let mut quick = Quick::open(
            Choice::Model(local),
            state,
            &settings,
            &shipped,
            test_keyring::MEMORY,
        );
        quick.draft.model = MODEL.into();
        state.quick = Some(quick);
    }
    ax.settle();
    let context = |ax: &mut Ax| -> Fallible<Option<u64>> {
        Ok(page(ax)?
            .quick
            .as_ref()
            .and_then(|q| q.draft.capabilities.as_ref())
            .map(|c| c.context_tokens))
    };

    // A new connection: the server's value goes in, named.
    report(Some(262_144));
    press(&mut ax, "Test connection")?;
    let filled =
        "Context size 262,144: reported by the server's model list (vLLM). Save to keep it.";
    ax.until("the reported context", |ax| {
        ax.texts.iter().any(|t| t == filled)
    })?;
    assert_eq!(context(&mut ax)?, Some(262_144));
    press(&mut ax, "Save")?;
    let saved = stored::read(&stored::user_file(&config))?;
    let declared = |s: &AssistSettings| {
        s.endpoints
            .first()
            .and_then(|e| e.capabilities.as_ref())
            .map(|c| c.context_tokens)
    };
    assert_eq!(declared(&saved), Some(262_144));

    // Saved: a lower report is warned of and only offered.
    report(Some(131_072));
    press(&mut ax, "Test again")?;
    let warned = "This connection declares 262,144, more than the 131,072 reported by the server's model list (vLLM): longer requests are refused.";
    ax.until("the warning", |ax| ax.texts.iter().any(|t| t == warned))?;
    assert_eq!(context(&mut ax)?, Some(262_144), "not replaced without Use");
    press(&mut ax, "Use 131,072")?;
    ax.settle();
    assert_eq!(context(&mut ax)?, Some(131_072));
    assert!(
        ax.texts
            .iter()
            .any(|t| t == "Context size 131,072: reported by the server's model list (vLLM)."),
        "{:?}",
        ax.texts
    );
    press(&mut ax, "Save")?;
    assert_eq!(
        declared(&stored::read(&stored::user_file(&config))?),
        Some(131_072)
    );

    // A server that reports nothing: the value stays, and it says so.
    report(None);
    press(&mut ax, "Test again")?;
    let silent = "The server does not report its context size; 131,072 is kept as declared.";
    ax.until("the silent server", |ax| {
        ax.texts.iter().any(|t| t == silent)
    })?;
    assert_eq!(context(&mut ax)?, Some(131_072));
    report(None);
    Ok(())
}

/// Settings › AI › Advanced shows the reasoning control and usual reasoning
/// rows, and Test connection displays the reasoning check verdict.
#[test]
fn advanced_reasoning_rows_and_test_connection_verdict_are_shown() -> Fallible {
    use sparksmith_assist::model::ReasoningCheck;
    use sparksmith_assist::model::reasoning::{Reasoning, ReasoningControl, ReasoningSetting};
    const MODEL: &str = "qwen-reasoning-ui-test";
    let mut ax = settings_at(LARGE)?;
    let shipped = Shipped::locate()?;
    let local = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback()))
        .ok_or("a local choice")?;
    {
        let state = page(&mut ax)?;
        let settings = state.settings.clone()?;
        let mut quick = Quick::open(
            Choice::Model(local),
            state,
            &settings,
            &shipped,
            test_keyring::MEMORY,
        );
        quick.draft.model = MODEL.into();
        quick.draft.reasoning = Some(ReasoningSetting {
            control: ReasoningControl::Effort {
                off_word: "none".into(),
            },
            default: Some(Reasoning::Medium),
        });
        state.quick = Some(quick);
    }
    ax.settle();

    test_keyring::report_reasoning(MODEL, Some(ReasoningCheck::Works));
    press(&mut ax, "Test connection")?;
    ax.until("reasoning works verdict", |ax| {
        ax.texts
            .iter()
            .any(|t| t == "Reasoning: works. None at off, some at high.")
    })?;

    test_keyring::report_reasoning(MODEL, Some(ReasoningCheck::NoEffect));
    press(&mut ax, "Test again")?;
    ax.until("reasoning no effect verdict", |ax| {
        ax.texts
            .iter()
            .any(|t| t.starts_with("Reasoning: had no effect."))
    })?;

    test_keyring::report_reasoning(MODEL, Some(ReasoningCheck::AlwaysOn));
    press(&mut ax, "Test again")?;
    ax.until("reasoning always on verdict", |ax| {
        ax.texts
            .iter()
            .any(|t| t.starts_with("Reasoning: always on."))
    })?;

    // Under Network & advanced, the endpoint editor exposes Reasoning control,
    // Usual reasoning, and the control-specific rows.
    open_rail_page(&mut ax, "Network & advanced")?;
    {
        let state = page(&mut ax)?;
        let mut draft = shipped.endpoint_presets[local].endpoint.clone();
        draft.model = MODEL.into();
        draft.reasoning = Some(ReasoningSetting {
            control: ReasoningControl::Effort {
                off_word: "none".into(),
            },
            default: Some(Reasoning::Medium),
        });
        state.editing = Some(Editing::Endpoint(Box::new(EndpointEdit {
            at: None,
            draft,
            key: String::new(),
            stored: false,
        })));
    }
    ax.settle();
    for label in ["Reasoning control", "Usual reasoning", "Word for off"] {
        scroll_to(&mut ax, Role::Label, label)?;
    }

    test_keyring::report_reasoning(MODEL, None);
    Ok(())
}

/// Built-in "Sparksmith account" provider: sign-in is the whole setup (no API
/// key field), shows native balance & monthly spend, blocks at zero balance
/// (Alpha 3 credit gate), and activates in one click when funded.
#[test]
fn sparksmith_account_provider_shows_balance_and_gates_zero_credit() -> Fallible {
    let mut ax = settings_at(LARGE)?;
    let shipped = Shipped::locate()?;
    let idx = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.provider == Wire::SparksmithAccount)
        .ok_or("a Sparksmith account preset")?;

    // 1. Signed out: shows clear sign-in words and Sign in button, no API key.
    test_keyring::ACCOUNT_SIGNED_IN.with(|s| *s.borrow_mut() = false);
    test_keyring::set_account_ai(None);
    ax.app.settings_window.ai.set_test_account(
        "https://hub.sparksmith.io".into(),
        Some(AccountView::SignedOut),
        true,
    );
    {
        let state = page(&mut ax)?;
        let settings = state.settings.clone()?;
        state.quick = Some(Quick::open(
            Choice::Model(idx),
            state,
            &settings,
            &shipped,
            test_keyring::MEMORY,
        ));
    }
    ax.settle();
    assert!(!ax.has(Role::PasswordInput, "API key"), "{}", ax.dump());
    assert!(
        !ax.has(Role::TextInput, "Model"),
        "Sparksmith account hides Model input: {}",
        ax.dump()
    );
    assert!(
        ax.texts.iter().any(|t| t == account::SIGNED_OUT_NOTE),
        "{:?}",
        ax.texts
    );
    assert!(ax.has(Role::Button, "Sign in…"), "{}", ax.dump());

    // 2. Signed in with €0.00 balance: shows €0.00 + warning and disables activation.
    test_keyring::ACCOUNT_SIGNED_IN.with(|s| *s.borrow_mut() = true);
    test_keyring::set_account_ai(Some(Ok(AccountAi {
        balance_neur: 0,
        available_neur: 0,
        month_neur: 0,
        allowed: true,
        ..AccountAi::default()
    })));
    ax.app.settings_window.ai.set_test_account(
        "https://hub.sparksmith.io".into(),
        Some(AccountView::SignedIn(Some("ada@example.com".into()))),
        true,
    );
    ax.until("zero balance rendered", |ax| {
        ax.texts.iter().any(|t| t == "€0.00")
    })?;
    assert!(
        ax.texts.iter().any(|t| t == account::ZERO_CREDIT_NOTE),
        "{:?}",
        ax.texts
    );
    assert!(
        ax.find(Role::Button, "Use Sparksmith account")?.disabled,
        "Alpha 3 gate must disable activation at €0.00"
    );

    // 3. Funded account (€4.82 balance, €0.18 this month): enables 1-click activation.
    test_keyring::set_account_ai(Some(Ok(AccountAi {
        balance_neur: 4_820_000_000,
        available_neur: 4_820_000_000,
        month_neur: 180_000_000,
        allowed: true,
        ..AccountAi::default()
    })));
    press(&mut ax, "Refresh")?;
    ax.until("funded balance rendered", |ax| {
        ax.texts.iter().any(|t| t == "€4.82") && ax.texts.iter().any(|t| t == "€0.18")
    })?;
    assert!(
        !ax.find(Role::Button, "Use Sparksmith account")?.disabled,
        "funded account must enable activation"
    );
    press(&mut ax, "Use Sparksmith account")?;
    ax.settle();
    let saved = stored::read(&stored::user_file(&ax.dir.path().join("config")))?;
    assert_eq!(saved.connection.as_deref(), Some("Sparksmith account"));
    assert_eq!(
        saved.run_endpoint().map(|e| e.provider),
        Some(Wire::SparksmithAccount)
    );

    test_keyring::ACCOUNT_SIGNED_IN.with(|s| *s.borrow_mut() = false);
    test_keyring::set_account_ai(None);
    Ok(())
}

/// Minimal Desktop AI-mode lock: when `plan_locked_sovereign` is true (or
/// `allowed_modes` restricts modes), EU Hybrid and Frontier buttons are
/// disabled with a subtle link to `hub.sparksmith.io`, while unlocked accounts
/// can freely switch modes.
#[test]
fn ai_mode_selector_honors_plan_locked_sovereign_and_allowed_modes() -> Fallible {
    use sparksmith_assist::model::AiPrivacyMode;
    use sparksmith_assist::model::account::AccountAiPreferences;

    let mut ax = settings_at(LARGE)?;
    ax.app
        .settings_window
        .ai
        .set_ai_preferences(Some(AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuSovereign,
            plan_locked_sovereign: true,
            allowed_modes: vec!["eu-sovereign".into()],
        }));
    ax.settle();
    scroll_to(&mut ax, Role::Button, "EU Sovereign")?;
    assert!(
        ax.find(Role::Button, "EU Hybrid")?.disabled,
        "EU Hybrid must be disabled when plan_locked_sovereign is true"
    );
    assert!(
        ax.find(Role::Button, "Frontier")?.disabled,
        "Frontier must be disabled when plan_locked_sovereign is true"
    );
    assert!(
        ax.texts.iter().any(|t| t == AI_MODE_PLAN_LOCKED),
        "expected plan lock hint: {:?}",
        ax.texts
    );
    assert!(
        ax.texts.iter().any(|t| t == AI_MODE_CREDIT_NOTE),
        "expected credit-burn note: {:?}",
        ax.texts
    );

    // Empty allowed_modes fails closed (F12): no mode is unrestricted.
    ax.app
        .settings_window
        .ai
        .set_ai_preferences(Some(AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuHybrid,
            plan_locked_sovereign: false,
            allowed_modes: Vec::new(),
        }));
    ax.settle();
    assert!(
        ax.find(Role::Button, "EU Sovereign")?.disabled,
        "empty allowed_modes must fail closed for EU Sovereign"
    );
    assert!(
        ax.find(Role::Button, "EU Hybrid")?.disabled,
        "empty allowed_modes must fail closed for EU Hybrid"
    );
    assert!(
        ax.find(Role::Button, "Frontier")?.disabled,
        "empty allowed_modes must fail closed for Frontier"
    );

    // Unlocked account with explicit allowed_modes enables all three modes,
    // hides the lock hint, and shows the active mode's credit-usage description.
    ax.app
        .settings_window
        .ai
        .set_ai_preferences(Some(AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuHybrid,
            plan_locked_sovereign: false,
            allowed_modes: AccountAiPreferences::all_modes(),
        }));
    ax.settle();
    assert!(!ax.find(Role::Button, "EU Sovereign")?.disabled);
    assert!(!ax.find(Role::Button, "EU Hybrid")?.disabled);
    assert!(!ax.find(Role::Button, "Frontier")?.disabled);
    assert!(!ax.texts.iter().any(|t| t == AI_MODE_PLAN_LOCKED));
    assert!(
        ax.texts
            .iter()
            .any(|t| t == ai_mode_description(AiPrivacyMode::EuHybrid)),
        "expected EU Hybrid description: {:?}",
        ax.texts
    );
    assert!(ax.texts.iter().any(|t| t == AI_MODE_CREDIT_NOTE));
    Ok(())
}

/// Beta.2 QA BUG-S1-12: Settings had no AI mode to find: the selector sat
/// in the folded Privacy section and drew nothing until the Hub had sent
/// the account's preferences. AI mode is now its own open section: signed
/// out it lists the three modes, none choosable, and says why; signed in it
/// reads, then says when the Hub did not answer; with a plan lock the lock
/// copy shows without unfolding anything.
#[test]
fn ai_mode_is_always_shown_and_says_why_it_cannot_be_chosen() -> Fallible {
    use sparksmith_assist::model::AiPrivacyMode;
    use sparksmith_assist::model::account::AccountAiPreferences;
    let mut ax = settings_at(SMALL)?;
    ax.app.settings_window.ai.set_test_account(
        "https://hub.sparksmith.io".into(),
        Some(AccountView::SignedOut),
        true,
    );
    ax.settle();
    scroll_to_text(&mut ax, "AI mode")?;
    for mode in ["EU Sovereign", "EU Hybrid", "Frontier"] {
        assert!(scroll_to(&mut ax, Role::Button, mode)?.disabled, "{mode}");
    }
    scroll_to_text(&mut ax, AI_MODE_SIGNED_OUT)?;
    scroll_to_text(&mut ax, AI_MODE_SCOPE)?;
    // Signed out, nothing is asked of the Hub.
    assert!(!ax.app.settings_window.ai.wants_ai_preferences());

    // Signed in: asked once, read, and said when it failed.
    ax.app.settings_window.ai.set_test_account(
        "https://hub.sparksmith.io".into(),
        Some(AccountView::SignedIn(Some("ada@example.com".into()))),
        true,
    );
    ax.settle();
    assert!(ax.app.settings_window.ai.wants_ai_preferences());
    assert!(!ax.app.settings_window.ai.wants_ai_preferences());
    scroll_to_text(&mut ax, AI_MODE_READING)?;
    ax.app.settings_window.ai.ai_preferences_unavailable();
    ax.settle();
    scroll_to_text(&mut ax, AI_MODE_UNREAD)?;

    // A plan lock: EU Sovereign only, and the generic lock copy, unfolded.
    ax.app
        .settings_window
        .ai
        .set_ai_preferences(Some(AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuSovereign,
            plan_locked_sovereign: true,
            allowed_modes: vec!["eu-sovereign".into()],
        }));
    ax.settle();
    assert!(!scroll_to(&mut ax, Role::Button, "EU Sovereign")?.disabled);
    assert!(ax.find(Role::Button, "EU Hybrid")?.disabled);
    assert!(ax.find(Role::Button, "Frontier")?.disabled);
    scroll_to_text(&mut ax, AI_MODE_PLAN_LOCKED)?;
    assert!(
        !ax.has(
            Role::Switch,
            "Help improve Sparksmith AI (opt-in, 30-day max retention)"
        ),
        "Privacy & AI Diagnostics stays folded"
    );
    Ok(())
}

/// Beta.2 QA BUG-S1-13: Ctrl+P "privacy" listed eleven unrelated "Show
/// or hide …" commands and no way to the AI mode. It now lists AI mode
/// (privacy)… and no Show or hide command; Enter opens Settings at AI mode.
#[test]
fn the_palette_finds_ai_mode_by_privacy_and_nothing_unrelated() -> Fallible {
    let mut ax = app_at(LARGE)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    // Whatever else on screen is named "Show or hide …" (not a row).
    let show_or_hide = |ax: &Ax| ax.dump().matches("Show or hide").count();
    let before = show_or_hide(&ax);
    ax.app.run_command(&ax.ctx, "app.palette");
    ax.settle();
    // The help search is made off the window's thread; until it is, the
    // palette ranks by letters. Wait for the search itself.
    let started = std::time::Instant::now();
    while ax.app.help.commands(&ax.app.engine, "privacy").is_none() {
        if started.elapsed() > std::time::Duration::from_secs(120) {
            return Err("the help search was never made".into());
        }
        ax.frame(vec![]);
    }
    ax.type_text("privacy");
    ax.settle();
    let dump = ax.dump();
    assert!(dump.contains("AI mode (privacy)…"), "{dump}");
    assert_eq!(show_or_hide(&ax), before, "{dump}");
    ax.key(egui::Key::Enter);
    ax.settle();
    assert!(ax.app.settings_window.is_open());
    assert_eq!(
        ax.app.settings_window.page(),
        crate::app::settings_window::SettingsPage::Ai
    );
    assert!(ax.texts.iter().any(|t| t == "AI mode"), "{:?}", ax.texts);
    scroll_to(&mut ax, Role::Button, "EU Sovereign")?;
    Ok(())
}

/// Beta.2 QA BUG-S1-15: Settings had no word of units. Inch and mil
/// display is deferred; Settings › Units & lists says lengths are in
/// millimetres and how to type an inch value meanwhile.
#[test]
fn settings_say_what_units_lengths_are_in() -> Fallible {
    let mut ax = settings_at(SMALL)?;
    open_rail_page(&mut ax, "Units & lists")?;
    scroll_to(&mut ax, Role::Label, "Lengths")?;
    assert!(
        ax.texts.iter().any(|t| t == "Millimetres"),
        "{:?}",
        ax.texts
    );
    scroll_to_text(&mut ax, crate::app::settings_window::UNITS_NOTE)?;
    Ok(())
}

/// Wave 3: When signed into a Sparksmith account, Settings › AI leads with
/// Balance / This month / AI mode and hides Model and API key rows; switching
/// to an own-key provider reveals API key, Model, and the Save/Cancel draft
/// footer.
#[test]
fn sparksmith_account_leads_with_balance_and_hides_model_and_api_key() -> Fallible {
    use sparksmith_assist::model::AiPrivacyMode;
    use sparksmith_assist::model::account::AccountAiPreferences;

    test_keyring::ACCOUNT_SIGNED_IN.with(|s| *s.borrow_mut() = true);
    test_keyring::set_account_ai(Some(Ok(AccountAi {
        balance_neur: 17_000_000_000,
        available_neur: 17_000_000_000,
        month_neur: 1_250_000_000,
        allowed: true,
        ..AccountAi::default()
    })));
    let mut ax = app_at(LARGE)?;
    ax.app.settings_window.ai.set_test_account(
        "https://hub.sparksmith.io".into(),
        Some(AccountView::SignedIn(Some("ada@sparksmith.io".into()))),
        true,
    );
    ax.app
        .settings_window
        .ai
        .set_ai_preferences(Some(AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuHybrid,
            plan_locked_sovereign: false,
            allowed_modes: AccountAiPreferences::all_modes(),
        }));
    ax.app
        .settings_window
        .open_section(crate::app::settings_window::SettingsSection::Ai);
    ax.until("account credit loaded", |ax| {
        ax.texts.iter().any(|t| t == "€17.00") && ax.texts.iter().any(|t| t == "€1.25")
    })?;

    assert!(ax.texts.iter().any(|t| t == "Sparksmith Account"));
    assert!(ax.texts.iter().any(|t| t == "Balance"));
    assert!(ax.texts.iter().any(|t| t == "This month"));
    assert!(ax.has(Role::Button, "EU Sovereign"));
    assert!(ax.has(Role::Button, "EU Hybrid"));
    assert!(ax.has(Role::Button, "Frontier"));
    assert!(
        !ax.has(Role::PasswordInput, "API key"),
        "Sparksmith Account must hide API key"
    );
    assert!(
        !ax.has(Role::TextInput, "Model"),
        "Sparksmith Account must hide Model input"
    );
    assert!(
        !ax.has(Role::Button, "Save"),
        "Sparksmith Account must not show own-key Save draft footer"
    );

    // Switching to an own-key provider reveals API key, Model, and Save/Cancel.
    let shipped = Shipped::locate()?;
    let anthropic_idx = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.provider == Wire::Anthropic)
        .ok_or("Anthropic preset")?;
    {
        let state = page(&mut ax)?;
        let settings = state.settings.clone()?;
        state.quick = Some(Quick::open(
            Choice::Model(anthropic_idx),
            state,
            &settings,
            &shipped,
            test_keyring::MEMORY,
        ));
    }
    ax.settle();
    assert!(ax.has(Role::PasswordInput, "API key"));
    assert!(ax.has(Role::TextInput, "Model"));
    assert!(ax.has(Role::Button, "Save"));
    assert!(ax.has(Role::Button, "Cancel"));

    test_keyring::ACCOUNT_SIGNED_IN.with(|s| *s.borrow_mut() = false);
    test_keyring::set_account_ai(None);
    Ok(())
}

/// Wave 3: Behaviour controls (Default mode Guided | Full auto, Ask before
/// changing the document toggle) apply live immediately without a Save button.
#[test]
fn behaviour_controls_apply_live_without_save_button() -> Fallible {
    let mut ax = settings_at(LARGE)?;
    assert_eq!(ax.app.assistant.conversation.mode, AssistantMode::Guided);
    press(&mut ax, "Full auto")?;
    ax.settle();
    assert_eq!(
        ax.app.assistant.conversation.mode,
        AssistantMode::FullAuto,
        "Full auto applies live to assistant conversation"
    );

    let ask_toggle = scroll_to(&mut ax, Role::Switch, "Ask before changing the document")?;
    let initial = ask_toggle.toggled.ok_or("toggled state")?;
    ax.click_at(ask_toggle.center());
    ax.settle();
    let saved = stored::read(&stored::user_file(&ax.dir.path().join("config")))?;
    let shipped = Shipped::locate()?;
    let edits_rule = saved.permissions_or(&shipped).edits;
    if initial {
        assert_eq!(edits_rule, Rule::Always);
    } else {
        assert_eq!(edits_rule, Rule::Ask);
    }
    Ok(())
}

/// Wave 3: Category rail switching and cross-page live search jump directly to
/// matching settings across DESIGN, SERVICES, and APP pages.
#[test]
fn category_rail_and_live_search_jump_between_pages() -> Fallible {
    use crate::app::settings_window::SettingsPage;

    let mut ax = app_at(LARGE)?;
    ax.app.settings_window.toggle();
    ax.settle();
    assert_eq!(ax.app.settings_window.page(), SettingsPage::RulesFab);

    // Click rail buttons across DESIGN / SERVICES / APP.
    open_rail_page(&mut ax, "Interface")?;
    assert_eq!(ax.app.settings_window.page(), SettingsPage::Interface);
    assert!(ax.has(Role::Label, "3D studio backdrop"));
    assert!(ax.has(Role::Label, "3D studio lighting"));
    assert!(ax.has(Role::Switch, "Auto-reload linked design"));

    // Type into Search settings and jump straight to Updates.
    let search_id = egui::Id::unique("settings-live-search");
    ax.ctx.memory_mut(|m| m.request_focus(search_id));
    ax.settle();
    ax.type_text("updates");
    ax.settle();
    assert!(ax.texts.iter().any(|t| t == "Search results"));
    assert!(
        ax.texts
            .iter()
            .any(|t| t == "Check for updates automatically")
    );
    press(&mut ax, "Open")?;
    ax.settle();
    assert_eq!(ax.app.settings_window.page(), SettingsPage::Updates);
    assert!(ax.has(Role::Button, "Check now"));
    Ok(())
}

/// F4: Numeric diagnostics (`metrics_only`) and conversation traces
/// (`full_trace`) are separate opt-in controls, both default OFF, clearly name
/// what eligible traces can store (request messages, assistant text, tool
/// call/result payloads including project details), and honor NDA / Sovereign locks.
#[test]
fn f4_telemetry_consent_controls_are_separate_default_off_and_disclose_stored_content() -> Fallible
{
    let mut ax = settings_at(LARGE)?;
    let config = ax.dir.path().join("config");

    // Defaults: both off.
    let initial = read_telemetry_consent(Some(&config), false);
    assert!(!initial.metrics_only);
    assert!(!initial.full_trace);

    unfold(&mut ax, "Privacy & AI Diagnostics")?;
    let metrics_toggle = scroll_to(
        &mut ax,
        Role::Switch,
        "Share numeric diagnostics (metrics only)",
    )?;
    assert_eq!(metrics_toggle.toggled, Some(false));
    let trace_toggle = scroll_to(
        &mut ax,
        Role::Switch,
        "Share conversation traces to improve Sparksmith AI (30-day max retention)",
    )?;
    assert_eq!(trace_toggle.toggled, Some(false));

    // Must explicitly disclose request messages, assistant text, and tool payloads including project details.
    assert!(
        ax.texts.iter().any(|t| t.contains("request messages")
            && t.contains("assistant text")
            && t.contains("tool call/result payloads")
            && t.contains("project details")),
        "trace opt-in must clearly disclose stored content: {:?}",
        ax.texts
    );

    // Turning ON metrics_only MUST NOT enable full_trace / extended_telemetry.
    let metrics_toggle = scroll_to(
        &mut ax,
        Role::Switch,
        "Share numeric diagnostics (metrics only)",
    )?;
    ax.click_at(metrics_toggle.center());
    ax.settle();
    let after_metrics = read_telemetry_consent(Some(&config), false);
    assert!(after_metrics.metrics_only);
    assert!(!after_metrics.full_trace);
    let stored_after_metrics = stored::read(&stored::user_file(&config))?;
    assert!(
        !stored_after_metrics.extended_telemetry,
        "enabling numeric diagnostics must not enable full conversation traces"
    );

    // Turning ON full_trace enables extended_telemetry independently; turning OFF metrics_only keeps full_trace ON.
    let trace_toggle = scroll_to(
        &mut ax,
        Role::Switch,
        "Share conversation traces to improve Sparksmith AI (30-day max retention)",
    )?;
    ax.click_at(trace_toggle.center());
    ax.settle();
    let metrics_toggle = scroll_to(
        &mut ax,
        Role::Switch,
        "Share numeric diagnostics (metrics only)",
    )?;
    ax.click_at(metrics_toggle.center());
    ax.settle();
    let after_trace_only = read_telemetry_consent(Some(&config), false);
    assert!(!after_trace_only.metrics_only);
    assert!(after_trace_only.full_trace);
    let stored_after_trace = stored::read(&stored::user_file(&config))?;
    assert!(stored_after_trace.extended_telemetry);

    // Project NDA / EU Sovereign lock suppresses BOTH regardless of user consent.
    let both_on = TelemetryConsent {
        metrics_only: true,
        full_trace: true,
    };
    assert_eq!(
        effective_telemetry_consent(both_on, true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );
    assert_eq!(effective_telemetry_consent(both_on, false), both_on);
    Ok(())
}

/// F4: Legacy `extended_telemetry: true` must NEVER be inherited into metrics
/// or full conversation trace consent when `ai-telemetry-consent.json` is
/// missing, corrupt, or unreadable; users must explicitly opt in under the new
/// disclosure, and `AssistSettings.extended_telemetry` stays reconciled to
/// `false` until then.
#[test]
fn f4_legacy_extended_telemetry_requires_explicit_reconfirmation() -> Fallible {
    let dir = tempfile::tempdir()?;
    let config = dir.path();

    // 1. Missing consent file + legacy_extended = true -> both OFF.
    assert_eq!(
        read_telemetry_consent(Some(config), true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );
    assert_eq!(
        read_telemetry_consent(None, true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );

    // 2. Legacy settings.json with extended_telemetry=true and no consent file:
    //    State::read keeps both switches OFF and reconciles settings.json to false.
    stored::write(
        &stored::user_file(config),
        &AssistSettings {
            extended_telemetry: true,
            ..AssistSettings::default()
        },
    )?;
    let mut page = read_page(config);
    let state = page.state();
    assert_eq!(
        state.telemetry_consent,
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );
    assert!(
        !state
            .settings
            .as_ref()
            .map_err(Clone::clone)?
            .extended_telemetry,
        "legacy extended_telemetry must be reconciled to false without explicit consent"
    );
    let persisted = stored::read(&stored::user_file(config))?;
    assert!(
        !persisted.extended_telemetry,
        "persisted AssistSettings.extended_telemetry must be reconciled to false"
    );

    // 3. Corrupt JSON in ai-telemetry-consent.json + legacy_extended = true -> both OFF.
    let consent_path = config.join(TELEMETRY_CONSENT_FILE);
    std::fs::write(&consent_path, b"{not valid json")?;
    assert_eq!(
        read_telemetry_consent(Some(config), true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );

    // Non-object JSON + legacy_extended = true -> both OFF.
    std::fs::write(&consent_path, b"true")?;
    assert_eq!(
        read_telemetry_consent(Some(config), true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );

    // 4. Unreadable consent file (directory at file path) + legacy_extended = true -> both OFF.
    std::fs::remove_file(&consent_path)?;
    std::fs::create_dir(&consent_path)?;
    assert_eq!(
        read_telemetry_consent(Some(config), true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );
    std::fs::remove_dir(&consent_path)?;

    // 5. Explicit opt-in persisted in ai-telemetry-consent.json loads accurately.
    let metrics_only = TelemetryConsent {
        metrics_only: true,
        full_trace: false,
    };
    write_telemetry_consent(config, metrics_only)?;
    assert_eq!(read_telemetry_consent(Some(config), false), metrics_only);
    assert_eq!(read_telemetry_consent(Some(config), true), metrics_only);

    let full_only = TelemetryConsent {
        metrics_only: false,
        full_trace: true,
    };
    write_telemetry_consent(config, full_only)?;
    assert_eq!(read_telemetry_consent(Some(config), false), full_only);

    let both_on = TelemetryConsent {
        metrics_only: true,
        full_trace: true,
    };
    write_telemetry_consent(config, both_on)?;
    assert_eq!(read_telemetry_consent(Some(config), false), both_on);
    Ok(())
}

/// F4: Every Desktop AI sender (chat turns in `assistant_host` and prompt/plugin
/// workflow runs in `assistant_run`) MUST read telemetry consent exclusively
/// from `ai-telemetry-consent.json`, even when legacy `settings.json` still has
/// `"extended_telemetry": true` on disk and cannot be rewritten (e.g. read-only).
#[test]
fn f4_all_senders_ignore_stale_legacy_extended_telemetry_even_when_settings_unwritable() -> Fallible
{
    let dir = tempfile::tempdir()?;
    let config = dir.path();
    let settings_file = stored::user_file(config);

    // Seed legacy settings.json with extended_telemetry: true and NO consent file.
    stored::write(
        &settings_file,
        &AssistSettings {
            extended_telemetry: true,
            ..AssistSettings::default()
        },
    )?;

    // Make both settings.json and its parent `assist/` directory read-only so any
    // best-effort atomic_write reconciliation fails and leaves stale
    // `"extended_telemetry": true` on disk, while `<config>/ai-telemetry-consent.json`
    // in the parent `<config>/` folder remains writable.
    let assist_dir = settings_file
        .parent()
        .ok_or("settings_file has parent dir")?
        .to_path_buf();
    let mut file_perms = std::fs::metadata(&settings_file)?.permissions();
    file_perms.set_readonly(true);
    std::fs::set_permissions(&settings_file, file_perms)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&assist_dir, std::fs::Permissions::from_mode(0o555))?;
    }

    // Ensure permissions are restored before TempDir cleanup even if an assertion fails.
    struct RestoreWritable {
        dir: std::path::PathBuf,
        file: std::path::PathBuf,
    }
    impl Drop for RestoreWritable {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o755));
                let _ =
                    std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o644));
            }
            #[cfg(not(unix))]
            {
                if let Ok(meta) = std::fs::metadata(&self.file) {
                    let mut p = meta.permissions();
                    p.set_readonly(false);
                    let _ = std::fs::set_permissions(&self.file, p);
                }
            }
        }
    }
    let _restore = RestoreWritable {
        dir: assist_dir,
        file: settings_file.clone(),
    };

    // Even after State::read runs (and its best-effort rewrite fails), legacy settings.json
    // still contains extended_telemetry=true on disk, while consent MUST remain OFF.
    let mut page = read_page(config);
    assert_eq!(
        page.state().telemetry_consent,
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );
    assert!(
        stored::read(&settings_file)?.extended_telemetry,
        "test precondition: read-only legacy settings.json still has extended_telemetry=true"
    );
    assert_eq!(
        read_telemetry_consent(Some(config), true),
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    );

    // 1. Both assistant_host (chat turns) AND assistant_run (prompt/plugin runs) MUST
    //    set extended_telemetry = false when ai-telemetry-consent.json is absent.
    let chat_headers = crate::app::assistant_host::build_chat_harness_headers(
        Some(config),
        false,
        "run-1".into(),
        1,
        None,
        "guided".into(),
        Some("converged".into()),
    );
    assert!(
        !chat_headers.extended_telemetry,
        "assistant_host must never send extended_telemetry from stale legacy settings.json"
    );
    assert_eq!(chat_headers.stop_reason, None);

    let run_headers = crate::app::assistant_run::build_run_harness_headers(
        Some(config),
        false,
        "run-1".into(),
        "guided".into(),
    );
    assert!(
        !run_headers.extended_telemetry,
        "assistant_run (prompt/plugin) must never send extended_telemetry from stale legacy settings.json"
    );

    // 2. Metrics-only opt-in with stale legacy extended_telemetry=true on disk:
    //    BOTH senders still keep extended_telemetry = false.
    write_telemetry_consent(
        config,
        TelemetryConsent {
            metrics_only: true,
            full_trace: false,
        },
    )?;
    assert!(
        !crate::app::assistant_host::build_chat_harness_headers(
            Some(config),
            false,
            "run-2".into(),
            1,
            None,
            "guided".into(),
            Some("converged".into()),
        )
        .extended_telemetry
    );
    assert!(
        !crate::app::assistant_run::build_run_harness_headers(
            Some(config),
            false,
            "run-2".into(),
            "guided".into(),
        )
        .extended_telemetry
    );

    // 3. Explicit full_trace opt-in enables BOTH senders when unlocked, and
    //    sovereign lock suppresses BOTH senders.
    write_telemetry_consent(
        config,
        TelemetryConsent {
            metrics_only: false,
            full_trace: true,
        },
    )?;
    let chat_opted_in = crate::app::assistant_host::build_chat_harness_headers(
        Some(config),
        false,
        "run-3".into(),
        2,
        None,
        "guided".into(),
        Some("converged".into()),
    );
    assert!(chat_opted_in.extended_telemetry);
    assert_eq!(chat_opted_in.stop_reason.as_deref(), Some("converged"));
    assert!(
        crate::app::assistant_run::build_run_harness_headers(
            Some(config),
            false,
            "run-3".into(),
            "guided".into(),
        )
        .extended_telemetry
    );

    let chat_sovereign = crate::app::assistant_host::build_chat_harness_headers(
        Some(config),
        true,
        "run-4".into(),
        3,
        None,
        "guided".into(),
        Some("converged".into()),
    );
    assert!(!chat_sovereign.extended_telemetry);
    assert_eq!(chat_sovereign.stop_reason, None);
    assert!(
        !crate::app::assistant_run::build_run_harness_headers(
            Some(config),
            true,
            "run-4".into(),
            "guided".into(),
        )
        .extended_telemetry
    );

    // 4. Toggling full_trace back OFF while legacy settings.json remains read-only
    //    (still holding extended_telemetry=true) immediately disables BOTH senders.
    write_telemetry_consent(
        config,
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        },
    )?;
    assert!(stored::read(&settings_file)?.extended_telemetry);
    assert!(
        !crate::app::assistant_host::build_chat_harness_headers(
            Some(config),
            false,
            "run-5".into(),
            4,
            None,
            "guided".into(),
            Some("converged".into()),
        )
        .extended_telemetry
    );
    assert!(
        !crate::app::assistant_run::build_run_harness_headers(
            Some(config),
            false,
            "run-5".into(),
            "guided".into(),
        )
        .extended_telemetry
    );
    Ok(())
}

/// F20: Opening Settings › AI via Home "Set up AI…" presents Sparksmith account
/// sign-in and Own API key side by side without stealing focus into the API key
/// box, and remembers explicit provider choices across close/reopen.
#[test]
fn f20_home_ai_setup_shows_side_by_side_paths_and_remembers_provider_choice() -> Fallible {
    let mut ax = app_at(LARGE)?;
    ax.app.settings_window.ai.focus_setup_choice();
    ax.app.settings_window.toggle();
    ax.settle();

    assert!(ax.app.settings_window.is_open());
    assert!(
        ax.has(Role::Button, "Sign in with Sparksmith"),
        "expected Sign in with Sparksmith option:\n{}",
        ax.dump()
    );
    assert!(
        ax.has(Role::Button, "Own API key"),
        "expected Own API key option:\n{}",
        ax.dump()
    );
    assert!(
        !key_focused(&ax),
        "Home Set up AI… must present both paths side by side without auto-focusing the API key field"
    );

    // Explicitly choosing Sparksmith account is remembered across Settings close & reopen.
    let shipped = Shipped::locate()?;
    let sparksmith_idx = shipped
        .endpoint_presets
        .iter()
        .position(|p| p.endpoint.provider == Wire::SparksmithAccount)
        .ok_or("Sparksmith account preset")?;
    ax.click(Role::Button, "Sign in with Sparksmith")?;
    ax.settle();
    assert_eq!(
        ax.app.settings_window.ai.preferred_choice,
        Some(Choice::Model(sparksmith_idx))
    );

    // Close and reopen Settings › AI: the explicit Sparksmith account choice stays selected.
    ax.app.settings_window.toggle();
    ax.settle();
    ax.app
        .settings_window
        .open_section(crate::app::settings_window::SettingsSection::Ai);
    ax.settle();
    assert_eq!(
        page(&mut ax)?.quick.as_ref().map(|q| q.choice),
        Some(Choice::Model(sparksmith_idx))
    );
    Ok(())
}
