//! Settings › AI (`docs/assistant-panel.md` §6.4). First, **Connection**:
//! where the chat's model comes from (Anthropic, OpenAI, a model server on
//! this computer, or an agent installed on this computer), and for a
//! hosted model one API key field, the model and Test connection. Then,
//! folded: **Advanced** (every connection, with server addresses,
//! declared capabilities and agent commands), the permissions per
//! kind of action, a model run's limits and the run profiles. There are
//! no per-turn caps on edits or calls. The workflows and each plugin's run
//! limits are Settings › Plugins (`settings_plugins.rs`), on the same file.
//!
//! What is set here is the person's `<config>/assist/settings.json`
//! (`sparksmith_assist::settings`), written at once and checked first; the
//! values it starts with, and Connection's choices, ship in the library. A
//! key is typed or pasted into a masked field (shown only while typing,
//! when asked), goes to the system keychain for the connection's base URL
//! when it is saved, and is never shown again, written to a file or kept in
//! the form; a key for plain HTTP to another computer is refused before it
//! is stored. Test connection sends one short request off the UI thread
//! (`sparksmith_assist::model::check_connection`). An agent is
//! configuration only: nothing here starts it. Profiles are files: a
//! built-in one is copied to edit, and the text is checked when it is
//! saved.
use super::settings_window::settings_cards as sc;
use crate::assistant::AssistantMode;
use crate::kit;
use crate::online_library::{AccountAction, AccountView};
use sparksmith_assist::AssistLibrary;
use sparksmith_assist::http::Silence;
use sparksmith_assist::model::account::{self, AccountAi};
use sparksmith_assist::model::context::Reported;
use sparksmith_assist::model::{Checked, Endpoint, KeySource, Secret, keys};
use sparksmith_assist::profile as run_profile;
use sparksmith_assist::settings::{
    self as stored, AgentSetting, AssistSettings, CONTEXT_RANGE, EndpointSetting, Network,
    OUTPUT_RANGE, ProfileEntry, ProfileSource, Rule, Shipped, Wait, Wire,
};
use sparksmith_assist::workflow::{self, HostCatalog, Listed, load};
use sparksmith_automation::cancel::Cancel;
use sparksmith_ui::{ui_kit, ui_kit::Button};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Separate desktop opt-in flags for AI numeric diagnostics (`metrics_only`)
/// versus conversation traces (`full_trace`) (`F4`).
///
/// Both default to `false` (off) and are suppressed whenever an NDA / EU
/// Sovereign project lock is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TelemetryConsent {
    /// Post-turn numeric diagnostics (`POST /v1/telemetry/turn-metrics`:
    /// timings, tool counts, board DRC/ERC scorecards — never prompts or tool payloads).
    pub metrics_only: bool,
    /// Conversation trace sharing (`X-Sparksmith-Extended-Telemetry`: eligible
    /// hosted turns may store request messages, assistant text, and tool
    /// call/result payloads including project details for up to 30 days).
    pub full_trace: bool,
}

const TELEMETRY_CONSENT_FILE: &str = "ai-telemetry-consent.json";

/// Read the desktop telemetry consent flags from `config_dir`.
///
/// Always defaults to both flags OFF (`TelemetryConsent { metrics_only: false,
/// full_trace: false }`) when `ai-telemetry-consent.json` is missing or fails
/// to read/parse — even if the legacy `extended_telemetry` flag was `true` —
/// because the legacy toggle did not disclose that conversation messages and
/// tool payloads could be stored. Users must explicitly opt in under the new
/// disclosure (`F4`).
pub(crate) fn read_telemetry_consent(
    config_dir: Option<&Path>,
    _legacy_extended: bool,
) -> TelemetryConsent {
    if let Some(dir) = config_dir
        && let Ok(bytes) = std::fs::read(dir.join(TELEMETRY_CONSENT_FILE))
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && val.is_object()
    {
        return TelemetryConsent {
            metrics_only: val
                .get("metrics_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            full_trace: val
                .get("full_trace")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        };
    }
    TelemetryConsent::default()
}

/// Persist the desktop telemetry consent flags beside `assist/settings.json`.
pub(crate) fn write_telemetry_consent(
    config_dir: &Path,
    consent: TelemetryConsent,
) -> Result<(), String> {
    std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let val = serde_json::json!({
        "metrics_only": consent.metrics_only,
        "full_trace": consent.full_trace,
    });
    let bytes = serde_json::to_vec_pretty(&val).map_err(|e| e.to_string())?;
    std::fs::write(config_dir.join(TELEMETRY_CONSENT_FILE), bytes).map_err(|e| e.to_string())
}

/// Effective telemetry consent after enforcing NDA / EU Sovereign project locks.
pub(crate) const fn effective_telemetry_consent(
    consent: TelemetryConsent,
    locked_sovereign: bool,
) -> TelemetryConsent {
    if locked_sovereign {
        TelemetryConsent {
            metrics_only: false,
            full_trace: false,
        }
    } else {
        consent
    }
}

/// Single authoritative desktop consent reader (`F4`): reads
/// `ai-telemetry-consent.json` directly (defaulting both flags OFF whenever
/// missing, corrupt, or unreadable) and enforces NDA / EU Sovereign locks.
/// Never trusts legacy `AssistSettings.extended_telemetry` from `settings.json`.
pub(crate) fn resolve_telemetry_consent(
    config_dir: Option<&Path>,
    locked_sovereign: bool,
) -> TelemetryConsent {
    effective_telemetry_consent(read_telemetry_consent(config_dir, false), locked_sovereign)
}

/// The system keychain, or a stand-in that never reaches it (tests).
#[derive(Clone, Copy)]
pub(crate) struct Keyring {
    has: fn(&Endpoint) -> bool,
    store: fn(&Endpoint, &Secret) -> Result<(), String>,
    delete: fn(&Endpoint) -> Result<bool, String>,
    has_account: fn(&str) -> bool,
}

#[cfg_attr(test, allow(dead_code))]
fn system_store(endpoint: &Endpoint, key: &Secret) -> Result<(), String> {
    keys::keychain_store(endpoint, key).map_err(|e| e.to_string())
}

#[cfg_attr(test, allow(dead_code))]
fn system_delete(endpoint: &Endpoint) -> Result<bool, String> {
    keys::keychain_delete(endpoint).map_err(|e| e.to_string())
}

impl Keyring {
    /// Whether it holds a key for `endpoint`.
    pub(crate) fn has(&self, endpoint: &Endpoint) -> bool {
        (self.has)(endpoint)
    }

    /// Whether it holds a signed-in Sparksmith account token for `registry_url`.
    pub(crate) fn has_account(&self, registry_url: &str) -> bool {
        (self.has_account)(registry_url)
    }

    #[cfg_attr(test, allow(dead_code))]
    const SYSTEM: Self = Self {
        has: keys::keychain_has,
        store: system_store,
        delete: system_delete,
        has_account: keys::account_token_has,
    };
}

/// Fetches `GET /v1/account/ai` off the UI thread: the registry base URL and
/// silence wait.
pub(crate) type AccountAiFetcher = fn(&str, Silence) -> Result<AccountAi, String>;

#[cfg_attr(test, allow(dead_code))]
fn system_account_ai(registry_url: &str, silence: Silence) -> Result<AccountAi, String> {
    let token = keys::account_token_get(registry_url)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| account::SIGNED_OUT_NOTE.to_owned())?;
    account::fetch_account_ai(registry_url, &token, silence).map_err(|e| e.to_string())
}

#[cfg(test)]
pub(crate) mod test_keyring {
    //! A keychain in memory, per test thread.
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    thread_local! {
        pub(crate) static KEYS: RefCell<BTreeMap<String, String>> = RefCell::default();
        pub(crate) static ACCOUNT_SIGNED_IN: RefCell<bool> = const { RefCell::new(false) };
    }

    /// Stand-in `GET /v1/account/ai` response shared with background test threads.
    pub(crate) static ACCOUNT_AI: std::sync::Mutex<Option<Result<AccountAi, String>>> =
        std::sync::Mutex::new(None);

    pub(crate) fn set_account_ai(reply: Option<Result<AccountAi, String>>) {
        if let Ok(mut slot) = ACCOUNT_AI.lock() {
            *slot = reply;
        }
    }

    pub(crate) fn fetch_account_ai(_registry_url: &str, _: Silence) -> Result<AccountAi, String> {
        ACCOUNT_AI
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| Err(account::SIGNED_OUT_NOTE.to_owned()))
    }

    fn has(e: &Endpoint) -> bool {
        KEYS.with(|k| k.borrow().contains_key(e.base()))
    }
    fn store(e: &Endpoint, key: &Secret) -> Result<(), String> {
        // The stand-in keeps that a key was stored, never its text.
        let _ = key;
        KEYS.with(|k| k.borrow_mut().insert(e.base().to_owned(), "stored".into()));
        Ok(())
    }
    fn delete(e: &Endpoint) -> Result<bool, String> {
        Ok(KEYS.with(|k| k.borrow_mut().remove(e.base()).is_some()))
    }
    fn has_account(_registry_url: &str) -> bool {
        ACCOUNT_SIGNED_IN.with(|s| *s.borrow())
    }

    pub(crate) const MEMORY: Keyring = Keyring {
        has,
        store,
        delete,
        has_account,
    };

    /// What the stand-in server reports of a model's context, by model id.
    /// Shared by every thread, since Test connection runs on its own; a
    /// test gives its model an id of its own.
    pub(crate) static REPORTS: std::sync::Mutex<BTreeMap<String, Reported>> =
        std::sync::Mutex::new(BTreeMap::new());

    /// What the stand-in server reports of the reasoning check, by model id.
    pub(crate) static REASONING: std::sync::Mutex<
        BTreeMap<String, sparksmith_assist::model::ReasoningCheck>,
    > = std::sync::Mutex::new(BTreeMap::new());

    /// The stand-in server reports `reported` for `model`, or nothing.
    pub(crate) fn report(model: &str, reported: Option<Reported>) {
        if let Ok(mut all) = REPORTS.lock() {
            match reported {
                Some(r) => all.insert(model.to_owned(), r),
                None => all.remove(model),
            };
        }
    }

    /// The stand-in server reports `verdict` for `model`'s reasoning check.
    pub(crate) fn report_reasoning(
        model: &str,
        verdict: Option<sparksmith_assist::model::ReasoningCheck>,
    ) {
        if let Ok(mut all) = REASONING.lock() {
            match verdict {
                Some(v) => all.insert(model.to_owned(), v),
                None => all.remove(model),
            };
        }
    }

    /// Test connection without a network: the model answers when a key
    /// came with the request or the server is on this computer, and the
    /// server reports what [`report`] set.
    pub(crate) fn check(
        setting: &EndpointSetting,
        key: Option<Secret>,
        _: Silence,
    ) -> Result<Checked, String> {
        let local = setting.endpoint().is_ok_and(|e| e.is_loopback());
        let account_ok = setting.provider == Wire::SparksmithAccount
            && ACCOUNT_AI
                .lock()
                .ok()
                .and_then(|s| {
                    s.as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map(account::is_alpha3_enabled)
                })
                .unwrap_or(false);
        if key.is_some() || local || account_ok {
            let model = setting.model.trim().to_owned();
            let context = REPORTS.lock().ok().and_then(|all| all.get(&model).copied());
            let reasoning = REASONING
                .lock()
                .ok()
                .and_then(|all| all.get(&model).copied());
            Ok(Checked {
                model,
                context,
                reasoning,
            })
        } else {
            Err("401: invalid x-api-key".into())
        }
    }
}

/// Test connection's one request, run off the UI thread: the setting, the
/// key typed (none: the keychain's, when there is one) and how long the
/// server may send nothing. The model that answered and the context the
/// server reports for it, or why not.
pub(crate) type Checker = fn(&EndpointSetting, Option<Secret>, Silence) -> Result<Checked, String>;

#[cfg_attr(test, allow(dead_code))]
fn system_check(
    setting: &EndpointSetting,
    typed: Option<Secret>,
    silence: Silence,
) -> Result<Checked, String> {
    let mut profile = setting.model_profile().map_err(|e| e.to_string())?;
    profile.silence = silence;
    let endpoint = if setting.provider == Wire::SparksmithAccount {
        let base = account::relay_base_url(&setting.base_url);
        Endpoint::parse(&base).map_err(|e| e.to_string())?
    } else {
        setting.endpoint().map_err(|e| e.to_string())?
    };
    let key = match typed {
        Some(key) => Some(key),
        None if setting.provider == Wire::SparksmithAccount => {
            let hub_url = sparksmith_io::settings::effective_registry_url("");
            keys::account_token_get(&hub_url).map_err(|e| e.to_string())?
        }
        None if endpoint.check_key_allowed().is_ok() => {
            KeySource::Keychain.resolve(&endpoint).ok().flatten()
        }
        None => None,
    };
    sparksmith_assist::model::check_connection(&profile, endpoint, key).map_err(|e| e.to_string())
}

/// Whether the chat can use what is set up: a model connection with its
/// key (in the keychain, or for Anthropic in `ANTHROPIC_API_KEY`), a signed-in
/// Sparksmith account, or a server on this computer. Why not, in the person's
/// words.
#[cfg(test)]
pub(crate) fn readiness(settings: &AssistSettings, keyring: Keyring) -> Result<(), String> {
    readiness_for(
        settings,
        keyring,
        sparksmith_io::settings::DEFAULT_REGISTRY_URL,
    )
}

/// The endpoint the chat runs on: the user's configured connection, or — when
/// no custom/BYO connection is configured yet and a Sparksmith account is
/// signed in — the shipped built-in Sparksmith AI relay preset.
pub(crate) fn effective_run_endpoint(
    settings: &AssistSettings,
    keyring: Keyring,
    registry_url: &str,
) -> Option<EndpointSetting> {
    effective_run_endpoint_with_account(settings, keyring, registry_url, false).0
}

/// Like [`effective_run_endpoint`], taking `known_signed_in` when the host
/// already knows the account is signed in (avoiding an extra keyring lookup).
pub(crate) fn effective_run_endpoint_with_signed_in(
    settings: &AssistSettings,
    keyring: Keyring,
    registry_url: &str,
    known_signed_in: bool,
) -> Option<EndpointSetting> {
    effective_run_endpoint_with_account(settings, keyring, registry_url, known_signed_in).0
}

/// Like [`effective_run_endpoint`], also returning any already-performed
/// `has_account` check so [`readiness_for`] never queries the keychain twice.
fn effective_run_endpoint_with_account(
    settings: &AssistSettings,
    keyring: Keyring,
    registry_url: &str,
    known_signed_in: bool,
) -> (Option<EndpointSetting>, Option<bool>) {
    // Respect an explicitly chosen connection first.
    if let Some(name) = settings.connection.as_deref()
        && let Some(explicit) = settings.endpoints.iter().find(|e| e.name == name)
    {
        return (Some(explicit.clone()), known_signed_in.then_some(true));
    }
    // When no explicit connection is selected and the user is signed into a
    // Sparksmith account, default to Sparksmith AI instead of silently picking
    // a stale BYOK endpoint.
    let has_acct = known_signed_in || keyring.has_account(registry_url);
    if has_acct {
        if let Some(saved_account) = settings
            .endpoints
            .iter()
            .find(|e| e.provider == Wire::SparksmithAccount)
        {
            return (Some(saved_account.clone()), Some(true));
        }
        if let Ok(shipped) = Shipped::locate()
            && let Some(preset) = shipped
                .endpoint_presets
                .iter()
                .find(|p| p.endpoint.provider == Wire::SparksmithAccount)
        {
            return (Some(preset.endpoint.clone()), Some(true));
        }
    }
    if let Some(first) = settings.endpoints.first() {
        return (Some(first.clone()), Some(has_acct));
    }
    (None, Some(has_acct))
}

/// Explicitly switch `settings` to use the built-in Sparksmith account provider,
/// adding the shipped preset if not already present, and return the updated
/// settings ready to save.
pub(crate) fn select_sparksmith_account_in(
    settings: &AssistSettings,
    shipped: &Shipped,
) -> Option<AssistSettings> {
    let mut next = settings.clone();
    if let Some(existing) = next
        .endpoints
        .iter()
        .find(|e| e.provider == Wire::SparksmithAccount)
    {
        next.connection = Some(existing.name.clone());
        return Some(next);
    }
    let preset = shipped
        .endpoint_presets
        .iter()
        .find(|p| p.endpoint.provider == Wire::SparksmithAccount)?;
    let mut endpoint = preset.endpoint.clone();
    endpoint.name = next.free_name(&endpoint.name);
    let name = endpoint.name.clone();
    next.endpoints.push(endpoint);
    next.connection = Some(name);
    Some(next)
}

pub(crate) fn readiness_for(
    settings: &AssistSettings,
    keyring: Keyring,
    registry_url: &str,
) -> Result<(), String> {
    readiness_for_with_signed_in(settings, keyring, registry_url, false)
}

/// Like [`readiness_for`], taking `known_signed_in` when the host already
/// knows the user is signed into Sparksmith Hub so we never re-probe the OS
/// keychain or BYOK entries unnecessarily.
pub(crate) fn readiness_for_with_signed_in(
    settings: &AssistSettings,
    keyring: Keyring,
    registry_url: &str,
    known_signed_in: bool,
) -> Result<(), String> {
    let (Some(setting), account_checked) =
        effective_run_endpoint_with_account(settings, keyring, registry_url, known_signed_in)
    else {
        return Err(NOT_CONNECTED.into());
    };
    setting
        .model_profile()
        .map_err(|_| NOT_CONNECTED.to_owned())?;
    if setting.provider == Wire::SparksmithAccount {
        let signed_in =
            known_signed_in || account_checked.unwrap_or_else(|| keyring.has_account(registry_url));
        return if signed_in {
            Ok(())
        } else {
            Err(account::SIGNED_OUT_NOTE.into())
        };
    }
    let endpoint = setting.endpoint().map_err(|_| NOT_CONNECTED.to_owned())?;
    let env = setting.provider == Wire::Anthropic
        && cfg!(not(test))
        && std::env::var("ANTHROPIC_API_KEY").is_ok_and(|v| !v.trim().is_empty());
    // A server on this computer, or one on the local network over plain
    // HTTP, takes no key: none is sent there.
    if endpoint.is_loopback() || endpoint.is_unencrypted() || has_key(keyring, &setting) || env {
        Ok(())
    } else {
        Err(NOT_CONNECTED.into())
    }
}

/// What Connection says of a model server on another computer over plain
/// HTTP.
pub(crate) const UNENCRYPTED: &str = "Unencrypted: the model's requests and replies cross your network in plain text. No key is sent.";

/// What the chat says when no model is connected.
pub(crate) const NOT_CONNECTED: &str = "No model connected";

/// What Connection uses: a shipped choice of model, an agent, or one of
/// the person's own model connections that no choice matches (set up
/// under Advanced).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Model(usize),
    Agent(usize),
    Saved(usize),
}

/// Test connection's state.
enum Check {
    Idle,
    Running(std::sync::mpsc::Receiver<Result<Checked, String>>, Cancel),
    /// What was found, and whether the reported context was filled in
    /// (a new connection's value, from its shipped choice).
    Passed(Checked, bool),
    Failed(String),
}

/// Connection's form: the model connection being set up, its key as typed
/// (never stored here past Save) and the test's state.
struct Quick {
    choice: Choice,
    /// The connection's place among the saved ones; none: a new one.
    at: Option<usize>,
    draft: EndpointSetting,
    key: String,
    /// The typed key shows (while typing only).
    show: bool,
    /// The keychain holds a key for the draft's URL.
    stored: bool,
    /// Replace was chosen: the key field shows over a stored key.
    replacing: bool,
    check: Check,
}

/// Whether the shipped choice `preset` is the saved connection `e`: the
/// same kind of server at the same address, or both on this computer.
fn same_server(preset: &EndpointSetting, e: &EndpointSetting) -> bool {
    let (Ok(a), Ok(b)) = (preset.endpoint(), e.endpoint()) else {
        return false;
    };
    preset.provider == e.provider && (a.base() == b.base() || (a.is_loopback() && b.is_loopback()))
}

impl Quick {
    /// The form for what the chat uses now; remembers the user's last explicit
    /// provider choice when no active connection is saved yet (or Sparksmith
    /// account when signed in with no explicit connection, avoiding unnecessary
    /// BYOK keychain probes).
    fn read(
        state: &State,
        settings: &AssistSettings,
        shipped: &Shipped,
        keyring: Keyring,
        account_signed_in: bool,
        preferred_choice: Option<Choice>,
    ) -> Self {
        let agent = settings
            .connection
            .as_deref()
            .and_then(|name| settings.agents.iter().find(|a| a.name == name))
            .and_then(|a| {
                shipped
                    .agent_presets
                    .iter()
                    .position(|p| p.agent.command == a.command)
            });
        if let Some(index) = agent {
            return Self::open(Choice::Agent(index), state, settings, shipped, keyring);
        }
        let endpoint_choice = |e: &EndpointSetting| {
            let at = settings.endpoints.iter().position(|s| s == e)?;
            Some(
                match shipped
                    .endpoint_presets
                    .iter()
                    .position(|p| same_server(&p.endpoint, e))
                {
                    Some(preset) => Choice::Model(preset),
                    None => Choice::Saved(at),
                },
            )
        };
        let explicit = settings
            .connection
            .as_deref()
            .and_then(|name| settings.endpoints.iter().find(|e| e.name == name))
            .and_then(endpoint_choice);
        let remembered = preferred_choice.filter(|c| match *c {
            Choice::Model(i) => i < shipped.endpoint_presets.len(),
            Choice::Saved(i) => i < settings.endpoints.len(),
            Choice::Agent(i) => i < shipped.agent_presets.len(),
        });
        let choice = explicit
            .or(remembered)
            .or_else(|| {
                account_signed_in.then(|| {
                    shipped
                        .endpoint_presets
                        .iter()
                        .position(|p| p.endpoint.provider == Wire::SparksmithAccount)
                        .map(Choice::Model)
                })?
            })
            .or_else(|| settings.endpoints.first().and_then(endpoint_choice))
            .unwrap_or(Choice::Model(0));
        Self::open(choice, state, settings, shipped, keyring)
    }

    /// The form for `choice`: a saved connection it matches, else a new
    /// one from the shipped choice with its default model.
    fn open(
        choice: Choice,
        state: &State,
        settings: &AssistSettings,
        shipped: &Shipped,
        keyring: Keyring,
    ) -> Self {
        let preset = match choice {
            Choice::Model(i) => shipped.endpoint_presets.get(i).map(|p| &p.endpoint),
            _ => None,
        };
        let (at, draft) = match (choice, preset) {
            (Choice::Saved(i), _) => (Some(i), settings.endpoints.get(i).cloned()),
            (_, Some(preset)) => {
                // The connection the chat uses first, then any other.
                let active = settings.run_endpoint();
                let found = active
                    .filter(|e| same_server(preset, e))
                    .or_else(|| settings.endpoints.iter().find(|e| same_server(preset, e)));
                match found {
                    Some(e) => (
                        settings.endpoints.iter().position(|s| s == e),
                        Some(e.clone()),
                    ),
                    None => {
                        let mut draft = preset.clone();
                        draft.name = settings.free_name(&draft.name);
                        if draft.model.trim().is_empty()
                            && draft.provider == Wire::Anthropic
                            && let Ok(library) = &state.library
                        {
                            draft.model = library.default_model.clone();
                        }
                        (None, Some(draft))
                    }
                }
            }
            _ => (None, None),
        };
        let draft = draft
            .or_else(|| shipped.endpoint_presets.first().map(|p| p.endpoint.clone()))
            .unwrap_or_else(|| EndpointSetting {
                harness_profile: None,
                name: String::new(),
                provider: Wire::Anthropic,
                base_url: String::new(),
                model: String::new(),
                timeout_minutes: None,
                capabilities: None,
                reasoning: None,
                thinking_budget: None,
            });
        let stored = if matches!(choice, Choice::Agent(_)) {
            false
        } else {
            has_key(keyring, &draft)
        };
        Self {
            choice,
            at,
            stored,
            draft,
            key: String::new(),
            show: false,
            replacing: false,
            check: Check::Idle,
        }
    }

    /// The draft's server is on this computer.
    fn local(&self) -> bool {
        self.draft.endpoint().is_ok_and(|e| e.is_loopback())
    }
}

/// The choices for one kind of action. An ask itself offers Allow once,
/// Allow for this session, Always allow and Deny.
fn rules() -> [(Rule, String); 4] {
    [
        (Rule::Ask, "Ask every time".to_owned()),
        (Rule::Session, "Ask once a session".to_owned()),
        (Rule::Always, "Always allow".to_owned()),
        (Rule::Deny, "Deny".to_owned()),
    ]
}

/// An endpoint being added or changed.
struct EndpointEdit {
    /// Its place in the list; none for a new one.
    at: Option<usize>,
    draft: EndpointSetting,
    /// Typed once; taken out of the form when the endpoint is saved.
    key: String,
    /// Whether the keychain holds a key for the draft's URL as opened.
    stored: bool,
}

/// An agent being added or changed; arguments one per line, variables
/// `NAME=value` one per line.
struct AgentEdit {
    at: Option<usize>,
    draft: AgentSetting,
    args: String,
    env: String,
}

enum Editing {
    Endpoint(Box<EndpointEdit>),
    Agent(Box<AgentEdit>),
}

/// The page as read when the window opened.
struct State {
    config: Option<PathBuf>,
    settings: Result<AssistSettings, String>,
    shipped: Result<Shipped, String>,
    library: Result<AssistLibrary, String>,
    profiles: Vec<ProfileEntry>,
    workflows: Vec<Listed>,
    /// Connection's form; read again after Advanced changes a connection.
    quick: Option<Quick>,
    editing: Option<Editing>,
    /// The user profile being edited: its name and text.
    profile: Option<(String, String)>,
    /// The last refusal, shown once at the top of the page.
    refusal: Option<String>,
    /// Lists showing every row.
    show_all: BTreeSet<&'static str>,
    /// Separate opt-in flags for numeric diagnostics vs. conversation traces (`F4`).
    telemetry_consent: TelemetryConsent,
}

impl State {
    fn read(config: Option<PathBuf>) -> Self {
        let mut settings = match &config {
            Some(c) => stored::read(&stored::user_file(c)).map_err(|e| e.to_string()),
            None => Err("No config folder: set SPARKSMITH_CONFIG_DIR or a home folder".into()),
        };
        let telemetry_consent = read_telemetry_consent(config.as_deref(), false);
        if let Ok(ref mut loaded) = settings
            && loaded.extended_telemetry != telemetry_consent.full_trace
        {
            loaded.extended_telemetry = telemetry_consent.full_trace;
            if let Some(dir) = config.as_deref()
                && stored::user_file(dir).exists()
            {
                let _ = stored::write(&stored::user_file(dir), loaded);
            }
        }
        let shipped_library = sparksmith_io::shipped::ShippedLibrary::locate().ok();
        let library = AssistLibrary::locate().map_err(|e| e.to_string());
        let shipped_workflows = shipped_library.as_ref().map(load::shipped_folder);
        let user_workflows = config.as_deref().map(load::user_folder);
        let workflows = load::list(
            shipped_workflows.as_deref(),
            user_workflows.as_deref(),
            &HostCatalog,
        );
        let mut state = Self {
            settings,
            shipped: Shipped::locate().map_err(|e| e.to_string()),
            profiles: Vec::new(),
            workflows,
            library,
            config,
            quick: None,
            editing: None,
            profile: None,
            refusal: None,
            show_all: BTreeSet::new(),
            telemetry_consent,
        };
        state.reload_profiles();
        state
    }

    fn profile_folder(&self) -> Option<PathBuf> {
        self.config.as_deref().map(run_profile::user_folder)
    }

    fn reload_profiles(&mut self) {
        let folder = self.profile_folder();
        self.profiles = match &self.library {
            Ok(library) => stored::profiles(library, folder.as_deref()),
            Err(_) => Vec::new(),
        };
    }

    /// Check and write `next`; the refusal is kept when it fails.
    fn commit(&mut self, mut next: AssistSettings) -> bool {
        let Some(config) = &self.config else {
            self.refusal = Some("No config folder to save to".into());
            return false;
        };
        next.extended_telemetry = self.telemetry_consent.full_trace;
        match stored::write(&stored::user_file(config), &next) {
            Ok(()) => {
                // Connections may have changed: Connection reads them again.
                if self.settings.as_ref().ok().is_none_or(|s| {
                    s.endpoints != next.endpoints
                        || s.agents != next.agents
                        || s.connection != next.connection
                }) {
                    self.quick = None;
                }
                self.settings = Ok(next);
                self.refusal = None;
                true
            }
            Err(e) => {
                self.refusal = Some(e.to_string());
                false
            }
        }
    }
}

/// State of `GET /v1/account/ai` in Settings › AI.
enum AccountCredit {
    Idle,
    Loading(std::sync::mpsc::Receiver<Result<AccountAi, String>>, Cancel),
    Ready(AccountAi),
    Failed(String),
}

/// Snapshot of the online library's sign-in handed in each frame by
/// `settings_window`.
struct AccountSnapshot {
    registry_url: String,
    view: Option<AccountView>,
}

impl Default for AccountSnapshot {
    fn default() -> Self {
        Self {
            registry_url: sparksmith_io::settings::effective_registry_url(""),
            view: None,
        }
    }
}

/// Settings › AI's state while the Settings window is open.
pub(crate) struct AiPage {
    /// The config folder; none: the user's, found when the page is read.
    config: Option<PathBuf>,
    keyring: Keyring,
    checker: Checker,
    account_fetcher: AccountAiFetcher,
    account: AccountSnapshot,
    /// Optional account AI mode preferences (including `plan_locked_sovereign`
    /// and `allowed_modes` from `GET /v1/account/ai/preferences`).
    ai_prefs: Option<account::AccountAiPreferences>,
    /// Newly chosen AI privacy mode to persist to Hub (claimed by the host).
    pending_ai_mode: Option<sparksmith_assist::model::AiPrivacyMode>,
    /// AI privacy mode currently being saved to Sparksmith Hub (kept separate
    /// from `ai_prefs.ai_mode` so relaxing a mode never displays as active
    /// before Hub confirms, `AUT-01-a`).
    saving_ai_mode: Option<sparksmith_assist::model::AiPrivacyMode>,
    /// Default assistant workflow mode (`Guided` | `Full auto`), mirrored live
    /// with `App.assistant.conversation.mode`.
    default_mode: AssistantMode,
    /// Set when the user toggles Default mode in Settings › AI.
    pending_default_mode: Option<AssistantMode>,
    /// The account's preferences were asked of the Hub since the window
    /// opened or the sign-in changed.
    ai_prefs_asked: bool,
    /// The asking failed (offline, or the Hub refused).
    ai_prefs_failed: bool,
    /// Error from the last `PUT /v1/account/ai/preferences` attempt.
    ai_mode_error: Option<String>,
    /// Frames AI mode is still to show, opened and in view (the
    /// palette's AI mode…).
    ai_mode_focus: u8,
    #[cfg(test)]
    account_override: bool,
    credit: AccountCredit,
    account_action: Option<AccountAction>,
    state: Option<State>,
    /// Connection is to show, opened and in view, with the key field
    /// focused (the chat's Connect a model…).
    focus: u8,
    /// Opened from Home "Set up AI…": bring Settings › AI into view showing
    /// Sparksmith account sign-in and BYOK side-by-side without stealing focus
    /// into a single provider's API key field (`F20`).
    setup_focus: u8,
    /// Last explicit provider choice made by the user in Settings › AI,
    /// remembered across Settings close/reopen (`F20`).
    preferred_choice: Option<Choice>,
    /// Connection saved what the chat uses since the app last asked.
    connected: bool,
}

impl Default for AiPage {
    fn default() -> Self {
        Self {
            config: None,
            #[cfg(not(test))]
            keyring: Keyring::SYSTEM,
            #[cfg(test)]
            keyring: test_keyring::MEMORY,
            #[cfg(not(test))]
            checker: system_check,
            #[cfg(test)]
            checker: test_keyring::check,
            #[cfg(not(test))]
            account_fetcher: system_account_ai,
            #[cfg(test)]
            account_fetcher: test_keyring::fetch_account_ai,
            account: AccountSnapshot::default(),
            ai_prefs: None,
            pending_ai_mode: None,
            saving_ai_mode: None,
            default_mode: AssistantMode::Guided,
            pending_default_mode: None,
            ai_prefs_asked: false,
            ai_prefs_failed: false,
            ai_mode_error: None,
            ai_mode_focus: 0,
            #[cfg(test)]
            account_override: false,
            credit: AccountCredit::Idle,
            account_action: None,
            state: None,
            focus: 0,
            setup_focus: 0,
            preferred_choice: None,
            connected: false,
        }
    }
}

impl AiPage {
    /// The page over the config folder `config` (tests).
    #[cfg(test)]
    pub fn at(config: PathBuf) -> Self {
        Self {
            config: Some(config),
            ..Self::default()
        }
    }

    /// Update the cached account AI mode preferences (`plan_locked_sovereign` /
    /// `allowed_modes`) from `GET /v1/account/ai/preferences`.
    pub fn set_ai_preferences(&mut self, prefs: Option<account::AccountAiPreferences>) {
        self.ai_prefs_failed = false;
        self.ai_mode_error = None;
        self.saving_ai_mode = None;
        self.ai_prefs = prefs;
    }

    /// Clear any previous AI mode save error banner in Settings › AI.
    pub fn clear_ai_mode_error(&mut self) {
        self.ai_mode_error = None;
    }

    /// Restore the previously committed AI privacy mode in Settings › AI and
    /// display an explicit error when `PUT /v1/account/ai/preferences` fails.
    pub fn restore_ai_mode_after_error(
        &mut self,
        committed: sparksmith_assist::model::AiPrivacyMode,
        error: String,
    ) {
        self.saving_ai_mode = None;
        if let Some(prefs) = self.ai_prefs.as_mut() {
            prefs.ai_mode = committed;
        }
        self.ai_mode_error = Some(error);
    }

    #[cfg(test)]
    pub(crate) fn shown_ai_mode(&self) -> Option<sparksmith_assist::model::AiPrivacyMode> {
        self.ai_prefs.as_ref().map(|p| p.ai_mode)
    }

    #[cfg(test)]
    pub(crate) fn saving_ai_mode(&self) -> Option<sparksmith_assist::model::AiPrivacyMode> {
        self.saving_ai_mode
    }

    #[cfg(test)]
    pub(crate) fn ai_mode_error(&self) -> Option<&str> {
        self.ai_mode_error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn apply_ai_mode_selection(
        &mut self,
        chosen: sparksmith_assist::model::AiPrivacyMode,
        signed_in: bool,
    ) {
        apply_ai_mode_selection_fields(
            &mut self.ai_prefs,
            &mut self.pending_ai_mode,
            &mut self.saving_ai_mode,
            &mut self.ai_mode_error,
            chosen,
            signed_in,
        );
    }

    /// Whether the host should ask the Hub for the account's AI mode
    /// preferences: signed in, not known yet and not asked since the window
    /// opened. True once per asking.
    pub fn wants_ai_preferences(&mut self) -> bool {
        let signed_in = matches!(self.account.view, Some(AccountView::SignedIn(_)));
        if signed_in && self.ai_prefs.is_none() && !self.ai_prefs_asked {
            self.ai_prefs_asked = true;
            return true;
        }
        false
    }

    /// The Hub did not answer the preferences asked for: say so rather
    /// than reading on.
    pub fn ai_preferences_unavailable(&mut self) {
        self.ai_prefs_failed = self.ai_prefs_asked && self.ai_prefs.is_none();
        if let Some(pending) = self.saving_ai_mode.take() {
            self.ai_mode_error = Some(format!(
                "Could not save AI mode ({}): Sparksmith Hub is unavailable.",
                ai_mode_label(pending)
            ));
        }
    }

    /// Show AI mode, opened and in view, when the page next draws.
    pub fn focus_ai_mode(&mut self) {
        self.ai_mode_focus = FOCUS_FRAMES;
    }

    /// Take an AI privacy mode change requested by the user in Settings › AI.
    pub fn take_ai_mode_change(&mut self) -> Option<sparksmith_assist::model::AiPrivacyMode> {
        self.pending_ai_mode.take()
    }

    /// Mirror the active conversation's workflow mode (`Guided` | `Full auto`).
    pub fn set_default_mode(&mut self, mode: AssistantMode) {
        self.default_mode = mode;
    }

    /// Take a live Default mode change toggled by the user in Settings › AI.
    pub fn take_default_mode_change(&mut self) -> Option<AssistantMode> {
        self.pending_default_mode.take()
    }

    /// Read again when next shown: the window opened or closed. A key
    /// typed and not saved goes with the form.
    pub fn reset(&mut self) {
        self.state = None;
        if let AccountCredit::Loading(_, cancel) = &self.credit {
            cancel.set();
        }
        self.credit = AccountCredit::Idle;
        self.ai_prefs_asked = false;
        self.ai_prefs_failed = false;
    }

    /// Updates the current online account sign-in snapshot for built-in AI.
    pub fn set_account(
        &mut self,
        registry_url: String,
        view: Option<AccountView>,
        may_sign_in: bool,
    ) {
        #[cfg(test)]
        if self.account_override {
            return;
        }
        self.apply_account(registry_url, view, may_sign_in);
    }

    #[cfg(test)]
    pub(crate) fn set_test_account(
        &mut self,
        registry_url: String,
        view: Option<AccountView>,
        may_sign_in: bool,
    ) {
        self.account_override = true;
        self.apply_account(registry_url, view, may_sign_in);
    }

    fn apply_account(
        &mut self,
        registry_url: String,
        view: Option<AccountView>,
        _may_sign_in: bool,
    ) {
        let was_signed_in = matches!(self.account.view, Some(AccountView::SignedIn(_)));
        let now_signed_in = matches!(view, Some(AccountView::SignedIn(_)));
        let url_changed = self.account.registry_url != registry_url;
        if was_signed_in != now_signed_in || url_changed {
            if let AccountCredit::Loading(_, cancel) = &self.credit {
                cancel.set();
            }
            self.credit = AccountCredit::Idle;
            // Another account, or none: its AI mode is read again.
            self.ai_prefs = None;
            self.pending_ai_mode = None;
            self.saving_ai_mode = None;
            self.ai_prefs_asked = false;
            self.ai_prefs_failed = false;
            self.ai_mode_error = None;
        }
        self.account = AccountSnapshot { registry_url, view };
    }

    /// Any sign-in button clicked inside Settings › AI › Connection.
    pub fn take_account_action(&mut self) -> Option<AccountAction> {
        self.account_action.take()
    }

    /// The config folder Settings › AI reads and writes: the page's own
    /// (tests), else the user's.
    pub fn config_dir(&self) -> Option<PathBuf> {
        self.config.clone().or_else(|| {
            sparksmith_io::settings::UserDirs::from_env()
                .ok()
                .map(|d| d.config)
        })
    }

    pub fn keyring(&self) -> Keyring {
        self.keyring
    }

    pub fn account_fetcher(&self) -> AccountAiFetcher {
        self.account_fetcher
    }

    /// Show Connection next: opened, in view, the key field focused.
    pub fn focus_connection(&mut self) {
        self.focus = FOCUS_FRAMES;
    }

    /// Show Settings › AI from Home "Set up AI…": present Sparksmith account
    /// sign-in and own-API-key setup side by side without auto-focusing a
    /// single provider's API key field (`F20`).
    pub fn focus_setup_choice(&mut self) {
        self.setup_focus = FOCUS_FRAMES;
    }

    /// Whether the AI section is to be brought into view this frame
    /// (Connection, Home AI setup, or AI mode).
    pub fn wants_focus(&self) -> bool {
        self.focus > 0 || self.setup_focus > 0 || self.ai_mode_focus > 0
    }

    /// Whether Connection saved what the chat uses since the last ask.
    pub fn take_connected(&mut self) -> bool {
        std::mem::take(&mut self.connected)
    }

    fn state(&mut self) -> &mut State {
        let config = self.config_dir();
        self.state.get_or_insert_with(|| State::read(config))
    }

    /// Settings › Network & advanced: network silence waits, external agent
    /// configurations (until executable in chat), and advanced custom model
    /// connections. Returns whether a network wait changed.
    pub fn network_and_advanced(&mut self, ui: &mut egui::Ui) -> bool {
        let keyring = self.keyring;
        let state = self.state();
        if let Some(why) = &state.refusal {
            kit::refusal_wrapped(ui, why);
        }
        let (settings, shipped) = match (&state.settings, &state.shipped) {
            (Ok(settings), Ok(shipped)) => (settings.clone(), shipped.clone()),
            (Err(why), _) | (_, Err(why)) => {
                kit::refusal_wrapped(ui, why);
                return false;
            }
        };

        // 1. Network timeouts
        sc::group_heading(ui, "Network timeouts");
        let before = settings.network_or(&shipped);
        let mut now = before;
        let usual = shipped.network;
        sc::card(ui, "settings-network-card", |ui| {
            let entries: [(&str, &str, &mut Wait, Wait); 7] = [
                (
                    "Online library search",
                    "Wait before giving up on a registry search",
                    &mut now.search,
                    usual.search,
                ),
                (
                    "Online library index",
                    "Wait before giving up while reading index shards",
                    &mut now.index,
                    usual.index,
                ),
                (
                    "Part download",
                    "Wait before giving up on a part package download",
                    &mut now.download,
                    usual.download,
                ),
                (
                    "Account and sign-in",
                    "Wait for account credit and sign-in requests",
                    &mut now.account,
                    usual.account,
                ),
                (
                    "Sign-out",
                    "Wait when telling the registry you signed out",
                    &mut now.sign_out,
                    usual.sign_out,
                ),
                (
                    "Counting a prompt's tokens",
                    "Wait before giving up on token-count requests",
                    &mut now.count,
                    usual.count,
                ),
                (
                    "Test connection",
                    "Wait for a model's test reply",
                    &mut now.check,
                    usual.check,
                ),
            ];
            for (idx, (label, desc, wait, usual)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    sc::divider(ui);
                }
                wait_card_rows(ui, label, desc, wait, usual, "s", &stored::SECONDS_RANGE);
            }
        });
        let mut network_changed = false;
        if now != before {
            let mut next = settings.clone();
            next.network = (now != shipped.network).then_some(now);
            network_changed = state.commit(next);
        }
        let settings = match &state.settings {
            Ok(s) => s.clone(),
            Err(_) => return network_changed,
        };

        // 2. External agents (non-runnable in chat yet; moved out of primary AI setup)
        sc::group_heading(ui, "External agents");
        sc::card(ui, "settings-external-agents-card", |ui| {
            external_agents_card(ui, state, &settings, &shipped);
        });
        let settings = match &state.settings {
            Ok(s) => s.clone(),
            Err(_) => return network_changed,
        };

        // 3. Advanced model connections
        sc::group_heading(ui, "Advanced connections");
        sc::card(ui, "settings-advanced-connections-card", |ui| {
            connections(ui, state, &settings, &shipped, keyring);
        });

        sc::footer_note(
            ui,
            "When a server sends nothing for the configured wait, the request is given up. Streams that keep arriving are never cut off.",
            None,
        );
        network_changed
    }

    /// Settings › Plugins: the installed workflows and each plugin's run
    /// limits.
    pub fn plugins(&mut self, ui: &mut egui::Ui) {
        plugins_page::plugins(ui, self.state())
    }

    /// The Account-led AI page (`SERVICES › AI`).
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let keyring = self.keyring;
        let checker = self.checker;
        let account_fetcher = self.account_fetcher;
        let focus = self.focus > 0;
        self.focus = self.focus.saturating_sub(1);
        let setup_focus = self.setup_focus > 0;
        self.setup_focus = self.setup_focus.saturating_sub(1);
        let ai_mode_focus = self.ai_mode_focus > 0;
        self.ai_mode_focus = self.ai_mode_focus.saturating_sub(1);
        let mut connected = false;
        let config = self.config_dir();
        let state = self.state.get_or_insert_with(|| State::read(config));
        let account = &self.account;
        let credit = &mut self.credit;
        let account_action = &mut self.account_action;
        if let Some(why) = &state.refusal {
            kit::refusal_wrapped(ui, why);
        }
        let settings = match &state.settings {
            Ok(settings) => settings.clone(),
            Err(why) => {
                kit::refusal_wrapped(ui, why);
                kit::hint(
                    ui,
                    "Fix or remove that file to change these settings",
                    "Nothing is saved over a file that can't be read.",
                );
                return;
            }
        };
        let shipped = match &state.shipped {
            Ok(shipped) => shipped.clone(),
            Err(why) => {
                kit::refusal_wrapped(ui, why);
                return;
            }
        };

        let account_signed_in = matches!(account.view, Some(AccountView::SignedIn(_)));
        let preferred_choice = self.preferred_choice;
        let mut quick = match state.quick.take() {
            Some(quick) => quick,
            None => Quick::read(
                state,
                &settings,
                &shipped,
                keyring,
                account_signed_in,
                preferred_choice,
            ),
        };
        // Provider choices on the primary AI page exclude non-runnable external
        // agents (those live under Network & advanced).
        let mut options: Vec<(Choice, String)> = shipped
            .endpoint_presets
            .iter()
            .enumerate()
            .map(|(i, p)| (Choice::Model(i), p.title.clone()))
            .collect();
        if let Choice::Saved(i) = quick.choice
            && let Some(e) = settings.endpoints.get(i)
        {
            options.push((quick.choice, format!("{} (from Advanced)", e.name)));
        }

        let is_sparksmith_account = matches!(quick.choice, Choice::Model(_) | Choice::Saved(_))
            && quick.draft.provider == Wire::SparksmithAccount;

        // 1. Connection / Account card (leads with Account for Sparksmith AI).
        sc::group_heading(
            ui,
            if is_sparksmith_account {
                "Sparksmith Account"
            } else {
                "Connection"
            },
        );
        let mut ai_mode_drawn = false;
        let mut chosen_mode = None;
        let mut focus_byok_key = focus;
        sc::card(ui, CONNECTION, |ui| {
            // Side-by-side connection path chooser matching the editor Assistant
            // whenever no provider is active yet (or when opened via Home "Set up AI…").
            let show_setup_paths =
                setup_focus || (!account_signed_in && settings.connection.is_none());
            if show_setup_paths {
                let sparksmith_preset = shipped
                    .endpoint_presets
                    .iter()
                    .position(|p| p.endpoint.provider == Wire::SparksmithAccount)
                    .map(Choice::Model);
                let byok_preset = shipped
                    .endpoint_presets
                    .iter()
                    .position(|p| p.endpoint.provider != Wire::SparksmithAccount)
                    .map(Choice::Model);
                let mut picked_sparksmith = false;
                let mut picked_byok = false;
                sc::setting_row(
                    ui,
                    "Connect via",
                    "Sparksmith account uses your credit (requests go to Sparksmith AI); own API key sends requests directly to your provider",
                    None,
                    290.0,
                    |ui| {
                        let byok_style = if !is_sparksmith_account && !setup_focus {
                            Button::Primary
                        } else {
                            Button::Normal
                        };
                        if ui_kit::button(ui, "Own API key", byok_style)
                            .on_hover_text(
                                "Connect Anthropic, OpenAI, or a local server using your own key",
                            )
                            .clicked()
                        {
                            picked_byok = true;
                        }
                        let acct_style = if is_sparksmith_account || setup_focus {
                            Button::Primary
                        } else {
                            Button::Normal
                        };
                        if ui_kit::button(ui, "Sign in with Sparksmith", acct_style)
                            .on_hover_text(
                                "Sign in to your Sparksmith account for AI credit and managed routing",
                            )
                            .clicked()
                        {
                            picked_sparksmith = true;
                        }
                    },
                );
                if picked_sparksmith {
                    if let Some(choice) = sparksmith_preset {
                        self.preferred_choice = Some(choice);
                        quick = Quick::open(choice, state, &settings, &shipped, keyring);
                    }
                    *account_action = Some(AccountAction::SignIn);
                } else if picked_byok {
                    let target = if is_sparksmith_account {
                        byok_preset.unwrap_or(Choice::Model(0))
                    } else {
                        quick.choice
                    };
                    self.preferred_choice = Some(target);
                    quick = Quick::open(target, state, &settings, &shipped, keyring);
                    focus_byok_key = true;
                }
                sc::divider(ui);
            }
            let mut choice = quick.choice;
            if sc::choice_row(
                ui,
                "Provider",
                "Sparksmith AI uses your account credit; other providers use your own key or local server",
                None,
                &mut choice,
                &options,
            ) {
                self.preferred_choice = Some(choice);
                quick = Quick::open(choice, state, &settings, &shipped, keyring);
            }
            let now_sparksmith = matches!(quick.choice, Choice::Model(_) | Choice::Saved(_))
                && quick.draft.provider == Wire::SparksmithAccount;
            sc::divider(ui);
            connected = match quick.choice {
                Choice::Agent(_) => {
                    sc::setting_row(
                        ui,
                        "External agent",
                        "External agents are configured under Network & advanced. Choose a model provider above to use the built-in chat.",
                        None,
                        120.0,
                        |_| {},
                    );
                    false
                }
                Choice::Model(_) | Choice::Saved(_) if now_sparksmith => {
                    ai_mode_drawn = true;
                    sparksmith_account_card(
                        ui,
                        state,
                        &settings,
                        &shipped,
                        keyring,
                        checker,
                        account_fetcher,
                        account,
                        credit,
                        account_action,
                        &mut self.ai_prefs,
                        self.ai_prefs_failed,
                        self.saving_ai_mode,
                        self.ai_mode_error.as_deref(),
                        ai_mode_focus,
                        &mut chosen_mode,
                        &mut quick,
                    )
                }
                Choice::Model(_) | Choice::Saved(_) => model_choice_card(
                    ui,
                    state,
                    &settings,
                    &shipped,
                    keyring,
                    checker,
                    &mut quick,
                    focus_byok_key,
                ),
            };
        });
        if connected {
            let check = std::mem::replace(&mut quick.check, Check::Idle);
            if let Ok(now) = state.settings.clone() {
                quick = Quick::read(
                    state,
                    &now,
                    &shipped,
                    keyring,
                    account_signed_in,
                    self.preferred_choice,
                );
            }
            quick.check = check;
        }

        // If the user is currently viewing an own-key or local provider, still
        // show the Account AI mode card right below so EU Sovereign / EU Hybrid
        // / Frontier and its plan lock remain immediately discoverable.
        if !ai_mode_drawn {
            if ai_mode_focus {
                ui.scroll_to_cursor(Some(egui::Align::TOP));
            }
            sc::group_heading(ui, "AI mode");
            sc::card(ui, AI_MODE, |ui| {
                chosen_mode = ai_mode_card_row(
                    ui,
                    self.ai_prefs.as_ref(),
                    account_signed_in,
                    self.ai_prefs_failed,
                    self.saving_ai_mode,
                    self.ai_mode_error.as_deref(),
                );
                ui.add_space(4.0);
                kit::note(ui, AI_MODE_SCOPE);
                ui.add_space(6.0);
            });
        }
        if let Some(chosen) = chosen_mode {
            let signed_in = account_signed_in || keyring.has_account(&account.registry_url);
            apply_ai_mode_selection_fields(
                &mut self.ai_prefs,
                &mut self.pending_ai_mode,
                &mut self.saving_ai_mode,
                &mut self.ai_mode_error,
                chosen,
                signed_in,
            );
        }

        // 2. Behaviour card — all settings here apply live immediately.
        let settings = state.settings.clone().unwrap_or(settings);
        sc::group_heading(ui, "Behaviour");
        sc::card(ui, "settings-ai-behaviour", |ui| {
            // Default mode: Guided | Full auto (live-synced with Assistant)
            let mut mode = self.default_mode;
            sc::setting_row(
                ui,
                "Default mode",
                "Guided pauses between stages (e.g. schematic → layout); Full auto runs straight through",
                None,
                190.0,
                |ui| {
                    if let Some(picked) = sc::segmented(
                        ui,
                        "settings-ai-default-mode",
                        mode,
                        &[
                            (
                                AssistantMode::Guided,
                                "Guided",
                                Some(
                                    "Pause at engineering checkpoints to inspect, drag parts, or steer",
                                ),
                                true,
                            ),
                            (
                                AssistantMode::FullAuto,
                                "Full auto",
                                Some("Run end-to-end without pausing at intermediate checkpoints"),
                                true,
                            ),
                        ],
                    ) {
                        mode = picked;
                    }
                },
            );
            if mode != self.default_mode {
                self.default_mode = mode;
                self.pending_default_mode = Some(mode);
            }

            sc::divider(ui);

            // Ask before changing the document (live-synced to permissions.edits)
            let mut perms = settings.permissions_or(&shipped);
            let mut ask_before_edits = !matches!(perms.edits, Rule::Always);
            if sc::toggle_row(
                ui,
                "Ask before changing the document",
                "Each individual board edit (e.g. placing a part or routing a track) waits for Allow",
                None,
                &mut ask_before_edits,
            ) {
                perms.edits = if ask_before_edits {
                    Rule::Ask
                } else {
                    Rule::Always
                };
                let mut next = settings.clone();
                next.permissions = (perms != shipped.permissions).then_some(perms);
                let _ = state.commit(next);
            }

            sc::divider(ui);

            // Reasoning effort (live-synced for the active connection or current draft)
            let mut reasoning = reasoning_page::current(&quick.draft);
            let before_level = reasoning.default;
            let levels: Vec<(
                Option<sparksmith_assist::model::reasoning::Reasoning>,
                String,
            )> = std::iter::once((None, "Only when asked".to_owned()))
                .chain(
                    sparksmith_assist::model::reasoning::Reasoning::ALL
                        .into_iter()
                        .map(|l| (Some(l), reasoning_page::level_words(l).to_owned())),
                )
                .collect();
            if sc::choice_row(
                ui,
                "Reasoning effort",
                "Higher is slower and uses more credit",
                None,
                &mut reasoning.default,
                &levels,
            ) && reasoning.default != before_level
            {
                quick.draft.reasoning = Some(reasoning.clone());
                if let Some(at) = quick.at
                    && let Ok(mut next) = state.settings.clone()
                    && let Some(slot) = next.endpoints.get_mut(at)
                {
                    slot.reasoning = Some(reasoning);
                    let _ = state.commit(next);
                }
            }
        });

        state.quick = Some(quick);

        // 3. Folded power-user controls (Permissions, Run limits, Profiles,
        //    Privacy & AI Diagnostics).
        let settings = state.settings.clone().unwrap_or(settings);
        ui.add_space(8.0);
        kit::section(
            ui,
            "settings-ai-permissions",
            "Permissions",
            false,
            None,
            |ui| permissions(ui, state, &settings, &shipped),
        );
        kit::section(
            ui,
            "settings-ai-run-limits",
            "Run limits",
            false,
            None,
            |ui| limits(ui, state, &settings, &shipped),
        );
        let profile_count = state.profiles.len();
        kit::section(
            ui,
            "settings-ai-profiles",
            "Profiles",
            false,
            Some(profile_count),
            |ui| profiles(ui, state),
        );
        kit::section(
            ui,
            "settings-ai-privacy-telemetry",
            "Privacy & AI Diagnostics",
            false,
            None,
            |ui| {
                let before = state.telemetry_consent;
                let mut metrics_only = before.metrics_only;
                let mut full_trace = before.full_trace;
                let metrics_toggled = sc::toggle_row(
                    ui,
                    "Share numeric diagnostics (metrics only)",
                    "Off by default. Sends turn timings, tool counts, and board DRC/ERC scorecards only — never request messages, assistant text, or tool payloads. Automatically disabled on NDA / EU Sovereign-locked projects.",
                    None,
                    &mut metrics_only,
                );
                sc::divider(ui);
                let trace_toggled = sc::toggle_row(
                    ui,
                    "Share conversation traces to improve Sparksmith AI (30-day max retention)",
                    "Off by default. Eligible hosted turns may store request messages, assistant text, and tool call/result payloads (including project details). Automatically disabled on NDA / EU Sovereign-locked projects.",
                    None,
                    &mut full_trace,
                );
                if metrics_toggled || trace_toggled {
                    let next_consent = TelemetryConsent {
                        metrics_only,
                        full_trace,
                    };
                    if let Some(dir) = state.config.as_deref() {
                        if let Err(err) = write_telemetry_consent(dir, next_consent) {
                            state.refusal = Some(err);
                        } else {
                            state.telemetry_consent = next_consent;
                            if full_trace != settings.extended_telemetry {
                                let mut next = settings.clone();
                                next.extended_telemetry = full_trace;
                                let _ = state.commit(next);
                            }
                        }
                    } else {
                        state.refusal = Some("No config folder to save to".into());
                    }
                }
            },
        );

        sc::footer_note(
            ui,
            "Changes apply at once.",
            Some((
                "Learn how the assistant uses your project",
                "guide/ai-setup",
            )),
        );
        self.connected |= connected;
    }
}

fn ai_mode_strictness(mode: sparksmith_assist::model::AiPrivacyMode) -> u8 {
    use sparksmith_assist::model::AiPrivacyMode;
    match mode {
        AiPrivacyMode::Frontier => 0,
        AiPrivacyMode::EuHybrid => 1,
        AiPrivacyMode::EuSovereign => 2,
    }
}

fn is_stricter_ai_mode(
    new_mode: sparksmith_assist::model::AiPrivacyMode,
    current_mode: sparksmith_assist::model::AiPrivacyMode,
) -> bool {
    ai_mode_strictness(new_mode) > ai_mode_strictness(current_mode)
}

/// Apply a user click on the AI mode selector (`AUT-01-a`):
/// - Rejects changes cleanly if signed out (never mutating displayed prefs).
/// - Applies a **stricter** choice locally at once while saving to Hub.
/// - Never displays a **relaxed** mode as active before Hub confirms: keeps
///   the stricter active mode selected and records `saving_ai_mode` so the UI
///   shows a `"Saving…"` status until Hub confirms or fails.
fn apply_ai_mode_selection_fields(
    ai_prefs: &mut Option<account::AccountAiPreferences>,
    pending_ai_mode: &mut Option<sparksmith_assist::model::AiPrivacyMode>,
    saving_ai_mode: &mut Option<sparksmith_assist::model::AiPrivacyMode>,
    ai_mode_error: &mut Option<String>,
    chosen: sparksmith_assist::model::AiPrivacyMode,
    signed_in: bool,
) {
    use sparksmith_assist::model::AiPrivacyMode;
    if !signed_in {
        *saving_ai_mode = None;
        *pending_ai_mode = None;
        *ai_mode_error = Some("Sign in to your Sparksmith account to change AI mode.".into());
        return;
    }
    let Some(prefs) = ai_prefs.as_mut() else {
        return;
    };
    if !prefs.is_mode_allowed(chosen) {
        return;
    }
    let current = if prefs.plan_locked_sovereign {
        AiPrivacyMode::EuSovereign
    } else {
        prefs.ai_mode
    };
    if chosen == current {
        if saving_ai_mode.is_some() {
            *saving_ai_mode = None;
            *ai_mode_error = None;
            *pending_ai_mode = Some(chosen);
        }
        return;
    }
    if is_stricter_ai_mode(chosen, current) {
        prefs.ai_mode = chosen;
    }
    *saving_ai_mode = Some(chosen);
    *ai_mode_error = None;
    *pending_ai_mode = Some(chosen);
}

/// Clean card row for AI mode (`EU Sovereign | EU Hybrid | Frontier`) used both
/// inside the Account-led card and as a standalone card when using an own key.
fn ai_mode_card_row(
    ui: &mut egui::Ui,
    prefs: Option<&account::AccountAiPreferences>,
    signed_in: bool,
    failed: bool,
    saving_mode: Option<sparksmith_assist::model::AiPrivacyMode>,
    save_error: Option<&str>,
) -> Option<sparksmith_assist::model::AiPrivacyMode> {
    use sparksmith_assist::model::AiPrivacyMode;
    let mut chosen = None;
    match prefs {
        Some(prefs) => {
            let any_locked = prefs.plan_locked_sovereign
                || (!prefs.allowed_modes.is_empty()
                    && AiPrivacyMode::ALL
                        .iter()
                        .any(|&m| !prefs.is_mode_allowed(m)));
            let active_mode = if prefs.plan_locked_sovereign {
                AiPrivacyMode::EuSovereign
            } else {
                prefs.ai_mode
            };
            sc::setting_row(
                ui,
                "AI mode",
                ai_mode_description(active_mode),
                None,
                310.0,
                |ui| {
                    let opts: Vec<(AiPrivacyMode, &str, Option<&str>, bool)> = AiPrivacyMode::ALL
                        .into_iter()
                        .map(|mode| {
                            let allowed = prefs.is_mode_allowed(mode);
                            let tip = if allowed {
                                ai_mode_description(mode)
                            } else {
                                AI_MODE_PLAN_LOCKED
                            };
                            (mode, ai_mode_label(mode), Some(tip), allowed)
                        })
                        .collect();
                    chosen = sc::segmented(ui, "settings-ai-mode-seg", active_mode, &opts);
                },
            );
            kit::note(ui, AI_MODE_CREDIT_NOTE);
            ui.add_space(4.0);
            if let Some(saving) = saving_mode {
                let pending_note = if saving != active_mode {
                    format!(
                        "Saving {}… {} remains active until Sparksmith Hub confirms.",
                        ai_mode_label(saving),
                        ai_mode_label(active_mode)
                    )
                } else {
                    format!("Saving {} to Sparksmith Hub…", ai_mode_label(saving))
                };
                kit::status(ui, &pending_note, kit::Tone::Note);
                ui.add_space(4.0);
            }
            if let Some(err) = save_error {
                kit::status(ui, err, kit::Tone::Error);
                ui.add_space(4.0);
            }
            if any_locked {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(AI_MODE_PLAN_LOCKED).small().weak());
                    ui.hyperlink_to(
                        egui::RichText::new("Manage on hub.sparksmith.io").small(),
                        "https://hub.sparksmith.io/account",
                    );
                });
                ui.add_space(4.0);
            }
        }
        None => {
            let note = match (signed_in, failed) {
                (false, _) => AI_MODE_SIGNED_OUT,
                (true, false) => AI_MODE_READING,
                (true, true) => AI_MODE_UNREAD,
            };
            sc::setting_row(ui, "AI mode", note, None, 310.0, |ui| {
                let opts: Vec<(AiPrivacyMode, &str, Option<&str>, bool)> = AiPrivacyMode::ALL
                    .into_iter()
                    .map(|mode| {
                        (
                            mode,
                            ai_mode_label(mode),
                            Some(ai_mode_description(mode)),
                            false,
                        )
                    })
                    .collect();
                let _ = sc::segmented(
                    ui,
                    "settings-ai-mode-seg-disabled",
                    AiPrivacyMode::EuSovereign,
                    &opts,
                );
            });
            if let Some(err) = save_error {
                ui.add_space(4.0);
                kit::status(ui, err, kit::Tone::Error);
            }
        }
    }
    chosen
}

/// Compact 3-way AI Mode selector honoring `plan_locked_sovereign` and
/// `allowed_modes` without adding billing/ledger/expiry UI to Desktop.
#[allow(dead_code)]
pub(crate) fn ai_mode_selector_ui(
    ui: &mut egui::Ui,
    prefs: &account::AccountAiPreferences,
) -> Option<sparksmith_assist::model::AiPrivacyMode> {
    ai_mode_card_row(ui, Some(prefs), true, false, None, None)
}

/// AI mode's section id.
pub(crate) const AI_MODE: &str = "settings-ai-mode";

/// What AI mode governs, and what it does not.
pub(crate) const AI_MODE_SCOPE: &str = "AI mode chooses where the requests the assistant sends \
     through your Sparksmith account are processed; EU Sovereign keeps them on EU Sovereign \
     infrastructure. With your own API key or a local model, requests go straight to that \
     provider and AI mode does not apply.";

/// Relative credit burn across the three hosted AI modes.
pub(crate) const AI_MODE_CREDIT_NOTE: &str = "EU Sovereign uses the fewest credits. EU Hybrid \
     escalates selectively (~2–4×); Frontier drains credits much faster (~10–15×).";

/// Generic lock notice when an account plan restricts hosted AI to EU Sovereign.
pub(crate) const AI_MODE_PLAN_LOCKED: &str = "Your plan restricts hosted AI to EU Sovereign.";

/// Why the modes cannot be chosen yet, signed out or not yet read.
pub(crate) const AI_MODE_SIGNED_OUT: &str = "Sign in to your Sparksmith account to choose. EU \
     Sovereign uses the fewest credits; EU Hybrid (~2–4×) and Frontier (~10–15×) drain credits \
     faster.";
pub(crate) const AI_MODE_READING: &str = "Reading your account's AI mode…";
pub(crate) const AI_MODE_UNREAD: &str = "Your account's AI mode could not be read from \
     Sparksmith Hub. Check the connection, then open Settings again.";

/// A mode as the selector names it (single canonical label set).
fn ai_mode_label(mode: sparksmith_assist::model::AiPrivacyMode) -> &'static str {
    use sparksmith_assist::model::AiPrivacyMode;
    match mode {
        AiPrivacyMode::EuSovereign => "EU Sovereign",
        AiPrivacyMode::EuHybrid => "EU Hybrid",
        AiPrivacyMode::Frontier => "Frontier",
    }
}

/// Concise routing and relative credit-usage summary for each AI mode.
pub(crate) fn ai_mode_description(mode: sparksmith_assist::model::AiPrivacyMode) -> &'static str {
    use sparksmith_assist::model::AiPrivacyMode;
    match mode {
        AiPrivacyMode::EuSovereign => "EU-only infrastructure · lowest credit usage.",
        AiPrivacyMode::EuHybrid => {
            "Balanced · EU default with surgical Frontier escalation (~2–4× credit usage)."
        }
        AiPrivacyMode::Frontier => {
            "Highest capability · drains credits much faster (~10–15× vs. EU Sovereign)."
        }
    }
}

/// Frames Connect a model… keeps Connection in view and the key field
/// focused: a window that just opened lays itself out first.
const FOCUS_FRAMES: u8 = 3;

/// Connection's section id.
const CONNECTION: &str = "settings-ai-connection";

/// What Connection says of a key in the keychain.
const STORED: &str = "Key stored in the system keychain";

/// The key field's id, for Paste and Connect a model….
fn key_field_id() -> egui::Id {
    egui::Id::unique("settings-ai-key")
}

fn start_account_ai(
    ctx: &egui::Context,
    fetcher: AccountAiFetcher,
    registry_url: &str,
    silence: Silence,
) -> AccountCredit {
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = Cancel::default();
    let stop = cancel.clone();
    let ctx = ctx.clone();
    let url = registry_url.to_owned();
    if std::thread::Builder::new()
        .name("account-ai".into())
        .spawn(move || {
            let reply = stop.scope(|| fetcher(&url, silence));
            let _ = tx.send(reply);
            ctx.request_repaint();
        })
        .is_err()
    {
        return AccountCredit::Failed("Could not start the account credit check".into());
    }
    AccountCredit::Loading(rx, cancel)
}

/// Account-led Sparksmith AI card: Account, Balance, This month, and AI mode
/// directly at the top of Settings › AI (no Model or API Key rows).
#[allow(clippy::too_many_arguments)]
fn sparksmith_account_card(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    shipped: &Shipped,
    keyring: Keyring,
    checker: Checker,
    account_fetcher: AccountAiFetcher,
    account_snap: &AccountSnapshot,
    credit: &mut AccountCredit,
    account_action: &mut Option<AccountAction>,
    ai_prefs: &mut Option<account::AccountAiPreferences>,
    ai_prefs_failed: bool,
    saving_ai_mode: Option<sparksmith_assist::model::AiPrivacyMode>,
    ai_mode_error: Option<&str>,
    ai_mode_focus: bool,
    chosen_mode: &mut Option<sparksmith_assist::model::AiPrivacyMode>,
    quick: &mut Quick,
) -> bool {
    let signed_in_name = match &account_snap.view {
        Some(AccountView::SignedIn(name)) => Some(name.clone()),
        _ => None,
    };
    let signed_in = signed_in_name.is_some() || keyring.has_account(&account_snap.registry_url);

    if !signed_in {
        match &account_snap.view {
            Some(AccountView::Reading) => {
                sc::setting_row(
                    ui,
                    "Account",
                    "Reading your Sparksmith account…",
                    None,
                    120.0,
                    |_| {},
                );
            }
            Some(AccountView::Requesting | AccountView::Code(_)) => {
                sc::setting_row(
                    ui,
                    "Account",
                    "Confirm sign-in in your browser (see Account & libraries)…",
                    None,
                    120.0,
                    |_| {},
                );
            }
            _ => {
                sc::setting_row(ui, "Account", account::SIGNED_OUT_NOTE, None, 130.0, |ui| {
                    if kit::primary(ui, "Sign in…", true).clicked() {
                        *account_action = Some(AccountAction::SignIn);
                    }
                });
            }
        }
        sc::divider(ui);
        if ai_mode_focus {
            ui.scroll_to_cursor(Some(egui::Align::TOP));
        }
        *chosen_mode = ai_mode_card_row(
            ui,
            ai_prefs.as_ref(),
            false,
            ai_prefs_failed,
            saving_ai_mode,
            ai_mode_error,
        );
        kit::note(ui, AI_MODE_SCOPE);
        ui.add_space(6.0);
        return false;
    }

    let who = signed_in_name
        .flatten()
        .unwrap_or_else(|| "Signed in".to_owned());
    sc::value_row(
        ui,
        "Account",
        "Signed in to Sparksmith Hub — models are routed automatically",
        &who,
    );

    if matches!(credit, AccountCredit::Idle) {
        let silence = Network::silence(settings.network_or(shipped).account);
        *credit = start_account_ai(
            ui.ctx(),
            account_fetcher,
            &account_snap.registry_url,
            silence,
        );
    }
    if let AccountCredit::Loading(rx, _) = credit {
        match rx.try_recv() {
            Ok(Ok(ai)) => *credit = AccountCredit::Ready(ai),
            Ok(Err(why)) => *credit = AccountCredit::Failed(why),
            Err(std::sync::mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *credit = AccountCredit::Failed(
                    "The account credit check ended without an answer".into(),
                );
            }
        }
    }

    if let Check::Running(rx, _) = &quick.check {
        match rx.try_recv() {
            Ok(Ok(checked)) => quick.check = Check::Passed(checked, false),
            Ok(Err(why)) => quick.check = Check::Failed(why),
            Err(std::sync::mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                quick.check = Check::Failed("The test ended without an answer".into());
            }
        }
    }

    let mut refresh = false;
    let mut use_it = false;
    let mut test = false;
    let mut stop = false;
    let running = matches!(quick.check, Check::Running(..));

    let active = quick
        .at
        .and_then(|at| settings.endpoints.get(at))
        .is_some_and(|e| e.provider == Wire::SparksmithAccount && *e == quick.draft)
        && settings.run_endpoint().map(|r| &r.name) == Some(&quick.draft.name)
        && settings
            .connection
            .as_deref()
            .is_none_or(|c| c == quick.draft.name);

    sc::divider(ui);
    let mut enabled_credit = false;
    let mut disabled_reason: Option<&'static str> = None;
    match credit {
        AccountCredit::Idle | AccountCredit::Loading(..) => {
            sc::value_row(
                ui,
                "Balance",
                "Prepaid AI credit on your Sparksmith account",
                "Reading your AI credit balance…",
            );
        }
        AccountCredit::Failed(why) => {
            let msg = why.clone();
            sc::setting_row(ui, "Balance", &msg, None, 110.0, |ui| {
                if ui_kit::button(ui, "Try again", Button::Normal).clicked() {
                    refresh = true;
                }
            });
        }
        AccountCredit::Ready(ai) => {
            let balance = if ai.available_neur < ai.balance_neur {
                format!(
                    "{} ({} free)",
                    account::format_eur(ai.balance_neur),
                    account::format_eur(ai.available_neur)
                )
            } else {
                account::format_eur(ai.balance_neur)
            };
            sc::metric_row(
                ui,
                "Balance",
                "Prepaid AI credit on your Sparksmith account",
                &balance,
                |ui| {
                    if ui_kit::button(ui, "Refresh", Button::Small).clicked() {
                        refresh = true;
                    }
                },
            );
            sc::divider(ui);
            sc::metric_row(
                ui,
                "This month",
                "AI credit used during the current billing month",
                &account::format_eur(ai.month_neur),
                |_| {},
            );

            enabled_credit = account::is_alpha3_enabled(ai);
            if !ai.allowed {
                kit::status(ui, account::NOT_ALLOWED_NOTE, kit::Tone::Warning);
                disabled_reason = Some(account::NOT_ALLOWED_NOTE);
            } else if ai.balance_neur <= 0 {
                kit::status(ui, account::ZERO_CREDIT_NOTE, kit::Tone::Warning);
                disabled_reason = Some(account::ZERO_CREDIT_NOTE);
            }
        }
    }

    sc::divider(ui);
    if ai_mode_focus {
        ui.scroll_to_cursor(Some(egui::Align::TOP));
    }
    *chosen_mode = ai_mode_card_row(
        ui,
        ai_prefs.as_ref(),
        true,
        ai_prefs_failed,
        saving_ai_mode,
        ai_mode_error,
    );

    if matches!(credit, AccountCredit::Ready(_)) {
        sc::divider(ui);
        let t = sparksmith_ui::theme::Tokens::get();
        let (dot, status_text) = match &quick.check {
            Check::Passed(_, _) => (Some(t.form_success), "Connected to Sparksmith AI."),
            Check::Running(..) => (None, "Waiting for the model's answer…"),
            Check::Failed(_) => (None, "Connection test failed"),
            Check::Idle if active && enabled_credit => (
                Some(t.form_success),
                "Set: the chat uses your Sparksmith account.",
            ),
            Check::Idle => (None, "Ready to activate for the assistant"),
        };
        let test_label = if matches!(quick.check, Check::Passed(..)) {
            "Test again"
        } else {
            "Test connection"
        };
        sc::status_action_row(ui, dot, status_text, |ui| {
            if running && ui_kit::button(ui, "Stop", Button::Normal).clicked() {
                stop = true;
            }
            if ui_kit::button(ui, test_label, Button::Enabled(enabled_credit && !running))
                .on_hover_text(TEST_TIP)
                .clicked()
            {
                test = true;
            }
            let response = kit::primary(ui, "Use Sparksmith account", enabled_credit && !active);
            use_it = response.clicked();
            if let Some(why) = disabled_reason {
                response.on_disabled_hover_text(why);
            }
        });
        if let Check::Failed(why) = &quick.check {
            kit::refusal_wrapped(ui, &format!("Test failed: {why}"));
            ui.add_space(4.0);
        }
    }

    if refresh {
        let silence = Network::silence(settings.network_or(shipped).account);
        *credit = start_account_ai(
            ui.ctx(),
            account_fetcher,
            &account_snap.registry_url,
            silence,
        );
    }
    if stop && let Check::Running(_, cancel) = &quick.check {
        cancel.set();
        quick.check = Check::Idle;
    }
    if test {
        let silence = Network::silence(settings.network_or(shipped).check);
        quick.check = start_check(ui.ctx(), checker, &quick.draft, "", silence);
        ui.ctx().request_repaint();
    }

    if !use_it {
        return false;
    }
    let mut edit = EndpointEdit {
        at: quick.at,
        draft: quick.draft.clone(),
        key: String::new(),
        stored: false,
    };
    let saved = save_endpoint(state, settings, keyring, &mut edit, true);
    quick.at = edit.at;
    saved
}

/// Own-key (Anthropic / OpenAI) or Local provider card: Provider, optional
/// Server address, API key (masked + Replace / Remove), Model, Test again
/// status row, and a Save / Cancel draft footer.
#[allow(clippy::too_many_arguments)]
fn model_choice_card(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    shipped: &Shipped,
    keyring: Keyring,
    checker: Checker,
    quick: &mut Quick,
    focus: bool,
) -> bool {
    let preset_local = match quick.choice {
        Choice::Model(i) => shipped
            .endpoint_presets
            .get(i)
            .is_some_and(|p| p.endpoint.endpoint().is_ok_and(|e| e.is_loopback())),
        _ => true,
    };
    if preset_local {
        let parsed = quick.draft.endpoint();
        let field = sc::text_row(
            ui,
            "Server address",
            "The server's base URL, as its documentation gives it",
            None,
            &mut quick.draft.base_url,
            "http://localhost:11434/v1",
            parsed.is_err(),
        );
        if let Err(why) = &parsed {
            kit::field_error(ui, &field, &why.to_string(), false);
        }
        sc::divider(ui);
    }
    let local = quick.local();
    let unencrypted = quick.draft.endpoint().is_ok_and(|e| e.is_unencrypted());
    let mut focus_key = focus;
    let mut changed = false;
    if unencrypted {
        ui.add_space(6.0);
        kit::note(ui, UNENCRYPTED);
        ui.add_space(6.0);
        sc::divider(ui);
    } else if !local {
        if quick.stored && !quick.replacing {
            let mut replace = false;
            let mut remove = false;
            sc::setting_row(
                ui,
                "API key",
                "Stored in the system keychain, never in project files",
                None,
                320.0,
                |ui| {
                    remove = ui_kit::button(ui, "Remove", Button::Small)
                        .on_hover_text("Remove the key from the system keychain")
                        .clicked();
                    replace = ui_kit::button(ui, "Replace", Button::Small)
                        .on_hover_text("Paste a new key in its place")
                        .clicked();
                    ui.label(
                        egui::RichText::new(STORED)
                            .small()
                            .color(sparksmith_ui::theme::Tokens::get().form_dim),
                    );
                },
            );
            if replace {
                quick.replacing = true;
                focus_key = true;
            }
            if remove {
                match quick.draft.endpoint().map_err(|e| e.to_string()) {
                    Ok(e) => match (keyring.delete)(&e) {
                        Ok(_) => {
                            quick.stored = false;
                            changed = true;
                            quick.check = Check::Idle;
                            state.refusal = None;
                        }
                        Err(why) => state.refusal = Some(why),
                    },
                    Err(why) => state.refusal = Some(why),
                }
            }
        }
        if !quick.stored || quick.replacing {
            key_card_row(ui, quick, focus_key);
        }
        sc::divider(ui);
    }
    sc::text_row(
        ui,
        "Model",
        "Used by the chat and the board workflow",
        None,
        &mut quick.draft.model,
        "The model's name, as your provider lists it",
        false,
    );

    let needs_key = !local && !unencrypted && !quick.stored && quick.key.trim().is_empty();
    let missing = if quick.draft.model.trim().is_empty() {
        Some("Type the model's name first")
    } else if needs_key {
        Some("Paste your API key first")
    } else if quick.draft.endpoint().is_err() {
        Some("Correct the server address first")
    } else {
        None
    };
    let active = quick.key.trim().is_empty()
        && quick
            .at
            .and_then(|at| settings.endpoints.get(at))
            .is_some_and(|e| *e == quick.draft)
        && settings.run_endpoint().map(|r| &r.name) == Some(&quick.draft.name)
        && settings
            .connection
            .as_deref()
            .is_none_or(|c| c == quick.draft.name);

    // Poll any running connection test before drawing status & buttons.
    if let Check::Running(rx, _) = &quick.check {
        match rx.try_recv() {
            Ok(Ok(checked)) => {
                let filled = quick.at.is_none()
                    && match (&checked.context, quick.draft.capabilities.as_mut()) {
                        (Some(reported), Some(c)) if c.context_tokens != reported.tokens => {
                            c.context_tokens = reported.tokens;
                            true
                        }
                        _ => false,
                    };
                quick.check = Check::Passed(checked, filled);
            }
            Ok(Err(why)) => quick.check = Check::Failed(why),
            Err(std::sync::mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                quick.check = Check::Failed("The test ended without an answer".into());
            }
        }
    }

    let running = matches!(quick.check, Check::Running(..));
    let mut save = false;
    let mut cancel_draft = false;
    let mut test = false;
    let mut stop = false;
    let mut keep = false;

    sc::divider(ui);
    let t = sparksmith_ui::theme::Tokens::get();
    let (dot, status_text) = match &quick.check {
        Check::Idle if active && (local || quick.stored) => (
            Some(t.form_success),
            format!("Set: the chat uses {}.", quick.draft.model.trim()),
        ),
        Check::Idle => (
            None,
            "Test sends one short message to check the key and model".to_owned(),
        ),
        Check::Running(..) => (None, "Waiting for the model's answer…".to_owned()),
        Check::Passed(checked, _) => (
            Some(t.form_success),
            format!("Connected: {} answered.", checked.model),
        ),
        Check::Failed(_) => (None, "Connection test failed".to_owned()),
    };
    let test_label = if matches!(quick.check, Check::Passed(..)) {
        "Test again"
    } else {
        "Test connection"
    };
    sc::status_action_row(ui, dot, &status_text, |ui| {
        if running && ui_kit::button(ui, "Stop", Button::Normal).clicked() {
            stop = true;
        }
        let mut resp = ui_kit::button(
            ui,
            test_label,
            Button::Enabled(missing.is_none() && !running),
        )
        .on_hover_text(TEST_TIP);
        if let Some(why) = missing {
            resp = resp.on_disabled_hover_text(why);
        }
        test = resp.clicked();
    });

    match &quick.check {
        Check::Passed(checked, filled) => {
            if let Some(check) = checked.reasoning {
                let (words, tone) = reasoning_page::check_words(check);
                kit::status(ui, &words, tone);
            }
            let (reported, filled) = (checked.context, *filled);
            if let Some(tokens) = context_rows(ui, &quick.draft, reported, filled)
                && let Some(c) = quick.draft.capabilities.as_mut()
            {
                c.context_tokens = tokens;
            }
        }
        Check::Failed(why) => {
            kit::refusal_wrapped(ui, &format!("Test failed: {why}"));
        }
        Check::Idle | Check::Running(..) => {}
    }

    // Draft Save / Cancel footer — shown ONLY for own-key / local connection forms.
    sc::divider(ui);
    ui.add_space(t.space_8);
    ui.horizontal(|ui| {
        if quick.replacing && ui_kit::button(ui, "Keep the stored key", Button::Normal).clicked() {
            keep = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let response = kit::primary(ui, "Save", missing.is_none() && !active);
            save = response.clicked();
            if let Some(why) = missing {
                response.on_disabled_hover_text(why);
            }
            let untouched_preset = settings.connection.is_none()
                && quick.at.is_none()
                && quick.key.is_empty()
                && !quick.replacing
                && matches!(
                    quick.choice,
                    Choice::Model(i)
                        if shipped
                            .endpoint_presets
                            .get(i)
                            .is_some_and(|p| p.endpoint == quick.draft)
                );
            let dirty = (!active && !untouched_preset) || !quick.key.is_empty() || quick.replacing;
            if ui_kit::button(ui, "Cancel", Button::Enabled(dirty))
                .on_hover_text("Discard unsaved connection edits")
                .clicked()
            {
                cancel_draft = true;
            }
        });
    });
    ui.add_space(t.space_8);

    if keep {
        quick.replacing = false;
        quick.key.clear();
        quick.show = false;
    }
    if cancel_draft {
        let choice = quick.choice;
        *quick = Quick::open(choice, state, settings, shipped, keyring);
        return changed;
    }
    if stop && let Check::Running(_, cancel) = &quick.check {
        cancel.set();
        quick.check = Check::Idle;
    }
    if test {
        let silence = Network::silence(settings.network_or(shipped).check);
        quick.check = start_check(ui.ctx(), checker, &quick.draft, &quick.key, silence);
        ui.ctx().request_repaint();
    }
    if !save {
        return changed;
    }
    let mut edit = EndpointEdit {
        at: quick.at,
        draft: quick.draft.clone(),
        key: std::mem::take(&mut quick.key),
        stored: quick.stored,
    };
    quick.show = false;
    let saved = save_endpoint(state, settings, keyring, &mut edit, true);
    quick.at = edit.at;
    quick.key = edit.key;
    quick.stored = edit.stored;
    if saved {
        quick.replacing = false;
    }
    saved
}

/// External agents card under `SERVICES › Network & advanced`: presets for
/// external CLI agents (configuration only until runnable in chat).
fn external_agents_card(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    shipped: &Shipped,
) {
    let mut activate: Option<usize> = None;
    for (idx, preset) in shipped.agent_presets.iter().enumerate() {
        if idx > 0 {
            sc::divider(ui);
        }
        let saved = settings
            .agents
            .iter()
            .position(|a| a.command == preset.agent.command);
        let active = saved
            .and_then(|i| settings.agents.get(i))
            .is_some_and(|a| settings.connection.as_deref() == Some(a.name.as_str()));
        let desc = if active {
            format!("Set: {} is the configured external agent.", preset.title)
        } else {
            format!(
                "Uses {} as installed on this computer; it signs in itself. The chat can't start agents yet.",
                preset.title
            )
        };
        sc::setting_row(ui, &preset.title, &desc, None, 156.0, |ui| {
            let label = format!("Use {}", preset.title);
            if kit::primary(ui, &label, !active).clicked() {
                activate = Some(idx);
            }
        });
    }
    if let Some(index) = activate
        && let Some(preset) = shipped.agent_presets.get(index)
    {
        let saved = settings
            .agents
            .iter()
            .position(|a| a.command == preset.agent.command);
        let mut next = settings.clone();
        let name = match saved.and_then(|i| next.agents.get(i)) {
            Some(a) => a.name.clone(),
            None => {
                let mut agent = preset.agent.clone();
                agent.name = settings.free_name(&agent.name);
                let name = agent.name.clone();
                next.agents.push(agent);
                name
            }
        };
        next.connection = Some(name);
        let _ = state.commit(next);
    }
}

/// Network wait row rendered inside a card (`Give up` / `No limit` + seconds).
fn wait_card_rows(
    ui: &mut egui::Ui,
    label: &str,
    description: &str,
    wait: &mut Wait,
    usual: Wait,
    unit: &str,
    range: &std::ops::RangeInclusive<u32>,
) -> bool {
    let before = *wait;
    let mut limited = matches!(wait, Wait::Limit(_));
    if sc::choice_row(
        ui,
        label,
        description,
        None,
        &mut limited,
        &[(true, "Give up".to_owned()), (false, "No limit".to_owned())],
    ) {
        *wait = match (limited, usual) {
            (false, _) => Wait::NO_LIMIT,
            (true, Wait::Limit(_)) => usual,
            (true, Wait::Never(_)) => Wait::Limit(*range.start()),
        };
    }
    if let Wait::Limit(after) = wait {
        ui.push_id(label, |ui| {
            let mut v = f64::from(*after);
            if sc::number_row(
                ui,
                "After",
                "Seconds of silence before giving up",
                None,
                &mut v,
                unit,
                f64::from(*range.start())..=f64::from(*range.end()),
            ) {
                *after = u32::try_from(whole(v)).unwrap_or(*range.end());
            }
        });
    }
    *wait != before
}

/// Masked API key row inside the Connection card with Paste and Show/Hide.
fn key_card_row(ui: &mut egui::Ui, quick: &mut Quick, focus: bool) {
    let id = key_field_id();
    let mut paste = false;
    sc::setting_row(
        ui,
        "API key",
        "Stored in the system keychain, never in project files",
        None,
        320.0,
        |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(
                    ui.available_width(),
                    sparksmith_ui::theme::Tokens::get().control_height,
                ),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let t = sparksmith_ui::theme::Tokens::get();
                    let shown = if quick.show { "Hide" } else { "Show" };
                    let buttons = 2.0 * (t.control_height * 2.2) + t.space_8;
                    let width = (ui.available_width() - buttons).max(t.control_height);
                    // Match `kit::text_field` unified input border & radius across Settings › AI.
                    let field_frame = egui::Frame::NONE
                        .fill(t.field)
                        .stroke(egui::Stroke::new(1.0, t.control_border))
                        .corner_radius(t.control_radius)
                        .inner_margin(egui::Margin::symmetric(t.space_8 as i8, 4));
                    let response = field_frame
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut quick.key)
                                    .id(id)
                                    .frame(egui::Frame::NONE)
                                    .password(!quick.show)
                                    .hint_text(key_hint(ui, width))
                                    .desired_width((width - 2.0 * t.space_8).max(40.0)),
                            )
                        })
                        .inner;
                    let response = kit::named_by_row(ui, response);
                    if focus {
                        response.request_focus();
                    }
                    paste = ui_kit::button(ui, "Paste", Button::Small)
                        .on_hover_text("Paste the key from the clipboard")
                        .clicked();
                    if ui_kit::button(ui, shown, Button::Small)
                        .on_hover_text(
                            "Show or hide the key while you type it; it is never shown once saved",
                        )
                        .clicked()
                    {
                        quick.show = !quick.show;
                    }
                },
            );
        },
    );
    if paste {
        ui.memory_mut(|m| m.request_focus(id));
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
    }
}

/// `n` with its thousands grouped: 262,144.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What Test connection found of the model's context: the value the server
/// reports and where it was read, beside what the connection declares. A
/// value the person may have typed is never replaced without their OK: Use
/// offers the server's. The value to put in when Use was pressed.
fn context_rows(
    ui: &mut egui::Ui,
    draft: &EndpointSetting,
    reported: Option<Reported>,
    filled: bool,
) -> Option<u64> {
    let Some(declared) = draft.capabilities.as_ref().map(|c| c.context_tokens) else {
        // Anthropic's own profile holds the context; what its models API
        // states is said, not kept.
        if let Some(r) = reported {
            kit::note(
                ui,
                &format!(
                    "Context size {}: reported by {}.",
                    grouped(r.tokens),
                    r.source.words()
                ),
            );
        }
        return None;
    };
    let Some(r) = reported else {
        kit::note(
            ui,
            &format!(
                "The server does not report its context size; {} is kept as declared.",
                grouped(declared)
            ),
        );
        return None;
    };
    let (tokens, from) = (grouped(r.tokens), r.source.words());
    if filled {
        kit::status(
            ui,
            &format!("Context size {tokens}: reported by {from}. Save to keep it."),
            kit::Tone::Note,
        );
        return None;
    }
    if declared == r.tokens {
        kit::note(ui, &format!("Context size {tokens}: reported by {from}."));
        return None;
    }
    if declared > r.tokens {
        kit::status(
            ui,
            &format!(
                "This connection declares {}, more than the {tokens} reported by {from}: \
                 longer requests are refused.",
                grouped(declared)
            ),
            kit::Tone::Warning,
        );
    } else {
        kit::note(
            ui,
            &format!(
                "Context size {tokens}: reported by {from}. This connection declares {}.",
                grouped(declared)
            ),
        );
    }
    let mut used = false;
    kit::actions(ui, |ui| {
        used = ui_kit::button(ui, format!("Use {tokens}"), Button::Normal)
            .on_hover_text("Put the server's context size in; Save keeps it")
            .clicked();
    });
    used.then_some(r.tokens)
}

const TEST_TIP: &str = "One request of a few tokens (at most 16 in reply), with no tools and no reasoning, so it costs next to nothing. A model on this computer costs nothing. Then it asks the server what context it gives the model (vLLM, llama.cpp, a LiteLLM proxy and Anthropic say; others do not), which costs no tokens. Where the connection has a reasoning control, two more short requests (at most 64 tokens of reply each), one at off and one at high, check that it works: a few hundred tokens on a hosted model.";

/// The empty key field's hint: the longest that fits the field whole
/// (beta.2 QA S1-18: "Paste your A…" was cut).
pub(super) fn key_hint(ui: &egui::Ui, width: f32) -> &'static str {
    let t = sparksmith_ui::theme::Tokens::get();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let room = width - 2.0 * ui.spacing().button_padding.x - t.space_4;
    let fits = |text: &str| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), font.clone(), t.text)
            .size()
            .x
            <= room
    };
    ["Paste your API key", "Paste the key", "Key"]
        .into_iter()
        .find(|hint| fits(hint))
        .unwrap_or("")
}

/// Start Test connection off the UI thread.
fn start_check(
    ctx: &egui::Context,
    checker: Checker,
    draft: &EndpointSetting,
    key: &str,
    silence: Silence,
) -> Check {
    let (tx, rx) = std::sync::mpsc::channel();
    let setting = draft.clone();
    let key = Secret::new(key);
    let wake = ctx.clone();
    let cancel = Cancel::default();
    let call = cancel.clone();
    match std::thread::Builder::new()
        .name("settings-ai-check".into())
        .spawn(move || {
            let _ = tx.send(call.scope(|| checker(&setting, key, silence)));
            wake.request_repaint();
        }) {
        Ok(_) => Check::Running(rx, cancel),
        Err(why) => Check::Failed(why.to_string()),
    }
}

fn connections(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    shipped: &Shipped,
    keyring: Keyring,
) {
    match state.editing.take() {
        Some(Editing::Endpoint(mut edit)) => {
            if !endpoint_form(ui, state, settings, shipped, keyring, &mut edit) {
                state.editing = Some(Editing::Endpoint(edit));
            }
            return;
        }
        Some(Editing::Agent(mut edit)) => {
            if !agent_form(ui, state, settings, &mut edit) {
                state.editing = Some(Editing::Agent(edit));
            }
            return;
        }
        None => {}
    }
    let rows: Vec<(String, String)> = settings
        .endpoints
        .iter()
        .map(|e| (e.name.clone(), e.summary()))
        .chain(
            settings
                .agents
                .iter()
                .map(|a| (a.name.clone(), format!("agent · {}", a.summary()))),
        )
        .collect();
    if rows.is_empty() {
        kit::note(
            ui,
            "No connection yet. Choose one under Connection, or add one here.",
        );
    }
    let max = if state.show_all.contains("connections") {
        rows.len()
    } else {
        kit::LIST_MAX_ROWS
    };
    let mut open = None;
    let shown = kit::list_frame(ui, rows.len(), max, |ui, index| {
        if let Some((name, summary)) = rows.get(index)
            && kit::summary_row(ui, &format!("{name} — {summary}"), Some("Edit"))
        {
            open = Some(index);
        }
    });
    if shown.show_all {
        state.show_all.insert("connections");
    }
    if let Some(index) = open {
        state.editing = Some(match settings.endpoints.get(index) {
            Some(e) => Editing::Endpoint(Box::new(EndpointEdit {
                at: Some(index),
                stored: has_key(keyring, e),
                draft: e.clone(),
                key: String::new(),
            })),
            None => {
                let at = index - settings.endpoints.len();
                match settings.agents.get(at) {
                    Some(a) => Editing::Agent(Box::new(agent_edit(Some(at), a.clone()))),
                    None => return,
                }
            }
        });
        return;
    }
    let mut choice = settings.connection.clone();
    let options: Vec<(Option<String>, String)> = std::iter::once((None, "None".to_owned()))
        .chain(settings.names().map(|n| (Some(n.to_owned()), n.to_owned())))
        .collect();
    if kit::choice_row(ui, "The chat uses", &mut choice, &options) {
        let mut next = settings.clone();
        next.connection = choice;
        state.commit(next);
    }
    let mut add_endpoint = None;
    kit::row(ui, "Add a model", |ui| {
        kit::dropdown_menu(ui, "settings-ai-add-endpoint", "Choose…", |ui| {
            for (index, preset) in shipped.endpoint_presets.iter().enumerate() {
                if ui.selectable_label(false, &preset.title).clicked() {
                    add_endpoint = Some(index);
                }
            }
        })
    });
    let mut add_agent = None;
    kit::row(ui, "Add an agent", |ui| {
        kit::dropdown_menu(ui, "settings-ai-add-agent", "Choose…", |ui| {
            for (index, preset) in shipped.agent_presets.iter().enumerate() {
                if ui.selectable_label(false, &preset.title).clicked() {
                    add_agent = Some(index);
                }
            }
        })
    });
    kit::hint(
        ui,
        "Each starts from a Connection choice you then edit",
        "An endpoint's key is kept in the system keychain. An agent signs in itself and is started by the chat, not here.",
    );
    if let Some(preset) = add_endpoint.and_then(|i| shipped.endpoint_presets.get(i)) {
        let mut draft = preset.endpoint.clone();
        draft.name = settings.free_name(&draft.name);
        if draft.model.trim().is_empty()
            && draft.provider == Wire::Anthropic
            && let Ok(library) = &state.library
        {
            draft.model = library.default_model.clone();
        }
        state.editing = Some(Editing::Endpoint(Box::new(EndpointEdit {
            at: None,
            stored: has_key(keyring, &draft),
            draft,
            key: String::new(),
        })));
    }
    if let Some(preset) = add_agent.and_then(|i| shipped.agent_presets.get(i)) {
        let mut draft = preset.agent.clone();
        draft.name = settings.free_name(&draft.name);
        state.editing = Some(Editing::Agent(Box::new(agent_edit(None, draft))));
    }
}

fn has_key(keyring: Keyring, endpoint: &EndpointSetting) -> bool {
    if endpoint.provider == Wire::SparksmithAccount {
        return false;
    }
    endpoint
        .endpoint()
        .is_ok_and(|e| e.check_key_allowed().is_ok() && (keyring.has)(&e))
}

fn agent_edit(at: Option<usize>, draft: AgentSetting) -> AgentEdit {
    AgentEdit {
        at,
        args: draft.args.join("\n"),
        env: draft
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n"),
        draft,
    }
}

/// A whole number from a number row whose range keeps it in bounds.
fn whole(value: f64) -> u64 {
    // The rows' ranges are within u64; a negative or NaN value is 0.
    value.round().max(0.0) as u64
}

fn number_u32(ui: &mut egui::Ui, label: &str, value: &mut u32, unit: &str, range: (u32, u32)) {
    let mut v = f64::from(*value);
    if kit::number_row(
        ui,
        label,
        &mut v,
        unit,
        f64::from(range.0)..=f64::from(range.1),
    ) {
        *value = u32::try_from(whole(v)).unwrap_or(range.1);
    }
}

fn number_u64(ui: &mut egui::Ui, label: &str, value: &mut u64, unit: &str, range: (u64, u64)) {
    // Token counts stay far below 2^53, so f64 holds them exactly.
    let mut v = *value as f64;
    if kit::number_row(ui, label, &mut v, unit, range.0 as f64..=range.1 as f64) {
        *value = whole(v);
    }
}

/// How long a request may hear nothing: given up after a time, or no limit.
/// `usual` is where a limit starts. Whether it changed.
fn wait_rows(
    ui: &mut egui::Ui,
    label: &str,
    wait: &mut Wait,
    usual: Wait,
    unit: &str,
    range: &std::ops::RangeInclusive<u32>,
) -> bool {
    let before = *wait;
    let mut limited = matches!(wait, Wait::Limit(_));
    if kit::choice_row(
        ui,
        label,
        &mut limited,
        &[(true, "Give up".to_owned()), (false, "No limit".to_owned())],
    ) {
        *wait = match (limited, usual) {
            (false, _) => Wait::NO_LIMIT,
            (true, Wait::Limit(_)) => usual,
            (true, Wait::Never(_)) => Wait::Limit(*range.start()),
        };
    }
    if let Wait::Limit(after) = wait {
        ui.push_id(label, |ui| {
            number_u32(ui, "After", after, unit, (*range.start(), *range.end()));
        });
    }
    *wait != before
}

/// The endpoint form; whether it closed.
fn endpoint_form(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    shipped: &Shipped,
    keyring: Keyring,
    edit: &mut EndpointEdit,
) -> bool {
    kit::form_heading(
        ui,
        if edit.at.is_some() {
            "Model connection"
        } else {
            "New model connection"
        },
    );
    let d = &mut edit.draft;
    kit::text_row(ui, "Name", &mut d.name);
    let before = d.provider;
    kit::choice_row(
        ui,
        "Provider",
        &mut d.provider,
        &[
            (Wire::Anthropic, "Anthropic".to_owned()),
            (Wire::Openai, "OpenAI or compatible".to_owned()),
            (Wire::SparksmithAccount, "Sparksmith account".to_owned()),
        ],
    );
    if d.provider != before {
        // What an OpenAI-compatible model can do is declared, starting
        // from the shipped preset's values; the Messages API and Sparksmith
        // account declare their own.
        d.capabilities = match d.provider {
            Wire::Anthropic | Wire::SparksmithAccount => None,
            Wire::Openai => shipped
                .endpoint_presets
                .iter()
                .find_map(|p| p.endpoint.capabilities.clone()),
        };
        // The first shipped choice of that kind says how it takes reasoning.
        d.reasoning = shipped
            .endpoint_presets
            .iter()
            .find(|p| p.endpoint.provider == d.provider)
            .and_then(|p| p.endpoint.reasoning.clone());
        if d.provider == Wire::SparksmithAccount {
            d.model = sparksmith_assist::model::account::SPARKSMITH_AI_MODEL.to_owned();
        }
    }
    let parsed = d.endpoint();
    let url = kit::checked_text_row(
        ui,
        "Server address",
        &mut d.base_url,
        "https://…",
        parsed.is_err(),
    );
    match &parsed {
        Err(why) => {
            kit::field_error(ui, &url, &why.to_string(), false);
        }
        Ok(e) => {
            kit::hint(
                ui,
                &format!("Requests go to {}", e.location()),
                "Your prompts, the board and datasheets go there.",
            );
        }
    }
    if d.provider == Wire::SparksmithAccount {
        d.model = sparksmith_assist::model::account::SPARKSMITH_AI_MODEL.to_owned();
        kit::value_row(
            ui,
            "Model",
            "Auto (managed by your Sparksmith AI privacy mode)",
        );
    } else {
        kit::text_row(ui, "Model", &mut d.model)
            .on_hover_text("The model id as the server knows it");
    }
    let mut harness = d.harness_profile.clone().unwrap_or_default();
    if kit::text_row(ui, "Harness profile", &mut harness)
        .on_hover_text("Leave empty to use the workflow or model's harness profile")
        .changed()
    {
        d.harness_profile = (!harness.is_empty()).then_some(harness);
    }
    let local = d.endpoint().is_ok_and(|e| e.is_loopback());
    let usual = shipped.reply_wait(d.provider, local);
    let mut wait = d.timeout_minutes.unwrap_or(usual);
    if wait_rows(
        ui,
        "When the model sends nothing",
        &mut wait,
        usual,
        "min",
        &stored::MINUTES_RANGE,
    ) {
        d.timeout_minutes = Some(wait);
    }
    kit::hint(
        ui,
        "A reply that keeps arriving is never cut off",
        "A model on this computer may send nothing while it loads, or until a whole reply is done. You can stop the wait at any time.",
    );
    if let Some(c) = &mut d.capabilities {
        number_u64(
            ui,
            "Context size",
            &mut c.context_tokens,
            "tokens",
            (*CONTEXT_RANGE.start(), *CONTEXT_RANGE.end()),
        );
        kit::check_row(ui, "Can use tools", &mut c.tool_calling);
        kit::check_row(ui, "Reads images", &mut c.vision);
        let mut own = c.output_tokens.is_some();
        if kit::check_row(ui, "Set the output limit", &mut own) {
            c.output_tokens = own.then_some(32_000.min(*OUTPUT_RANGE.end()));
        }
        if let Some(out) = &mut c.output_tokens {
            number_u32(
                ui,
                "Output",
                out,
                "tokens",
                (*OUTPUT_RANGE.start(), *OUTPUT_RANGE.end()),
            );
        }
        kit::hint(
            ui,
            "Declare what this model can do; Test connection reads the context size where the server reports it",
            "Without PDF reading the datasheets' text is sent; pages go as images only to a model that takes them. A model that can't call tools can't be used by the chat.",
        );
    }
    reasoning_page::rows(ui, d);
    if d.provider == Wire::SparksmithAccount {
        kit::value_row(ui, "API key", "Uses your signed-in Sparksmith account");
    } else {
        let key_state = if edit.stored {
            "Stored in the system keychain"
        } else {
            "None stored"
        };
        kit::value_row(ui, "API key", key_state);
        kit::row(ui, "New API key", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut edit.key)
                    .password(true)
                    .hint_text("Type to store or replace")
                    .desired_width(ui.available_width()),
            )
        })
        .on_hover_text(
            "Kept in the system keychain for this base URL when you save, and never shown again. Leave empty for a server that takes none.",
        );
    }
    let mut close = false;
    kit::actions(ui, |ui| {
        if kit::primary(ui, "Save", true).clicked() {
            close = save_endpoint(state, settings, keyring, edit, false);
        }
        if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
            close = true;
        }
        if edit.stored
            && ui_kit::button(ui, "Remove key", Button::Normal)
                .on_hover_text("Remove this URL's key from the system keychain")
                .clicked()
        {
            match edit.draft.endpoint().map_err(|e| e.to_string()) {
                Ok(e) => match (keyring.delete)(&e) {
                    Ok(_) => edit.stored = false,
                    Err(why) => state.refusal = Some(why),
                },
                Err(why) => state.refusal = Some(why),
            }
        }
        if let Some(at) = edit.at
            && ui_kit::button(ui, "Remove", Button::Normal)
                .on_hover_text(
                    "Remove this connection; its key goes when no other connection uses the address",
                )
                .clicked()
        {
            close = remove_endpoint(state, settings, keyring, at);
        }
    });
    if close {
        edit.key.clear();
    }
    close
}

/// Save the endpoint and then its key, and with `use_it` make it what the
/// chat uses. If only the settings write succeeds, retain the masked draft
/// and bind its retry to the record just saved.
fn save_endpoint(
    state: &mut State,
    settings: &AssistSettings,
    keyring: Keyring,
    edit: &mut EndpointEdit,
    use_it: bool,
) -> bool {
    let typed = std::mem::take(&mut edit.key);
    let key = Secret::new(&typed);
    let mut next = settings.clone();
    match edit.at.and_then(|at| next.endpoints.get_mut(at)) {
        Some(slot) => {
            let before = slot.name.clone();
            *slot = edit.draft.clone();
            if next.connection.as_deref() == Some(before.as_str()) {
                next.connection = Some(edit.draft.name.clone());
            }
        }
        None => next.endpoints.push(edit.draft.clone()),
    }
    if use_it {
        next.connection = Some(edit.draft.name.clone());
    }
    if let Err(why) = next.check() {
        state.refusal = Some(why);
        return false;
    }
    let endpoint = match edit.draft.endpoint() {
        Ok(e) => e,
        Err(why) => {
            state.refusal = Some(why.to_string());
            return false;
        }
    };
    if key.is_some()
        && let Err(why) = endpoint.check_key_allowed()
    {
        state.refusal = Some(why.to_string());
        return false;
    }
    if !state.commit(next) {
        return false;
    }
    if let Some(previous) = edit.at.and_then(|i| settings.endpoints.get(i)) {
        clean_unused_key(state, keyring, previous);
    }
    edit.at = Some(
        edit.at
            .filter(|&i| i < settings.endpoints.len())
            .unwrap_or(settings.endpoints.len()),
    );
    edit.stored = has_key(keyring, &edit.draft);
    if let Some(key) = key {
        if let Err(why) = (keyring.store)(&endpoint, &key) {
            let why = why.replace(typed.trim(), "[redacted]");
            let mut message = format!(
                "Connection settings saved. The keychain could not store the key. Retry Save after resolving the keychain error ({why})."
            );
            if let Some(cleanup) = state.refusal.take() {
                message.push(' ');
                message.push_str(&cleanup);
            }
            state.refusal = Some(message);
            edit.key = typed;
            return false;
        }
        edit.stored = true;
    }
    true
}

fn remove_endpoint(
    state: &mut State,
    settings: &AssistSettings,
    keyring: Keyring,
    at: usize,
) -> bool {
    let mut next = settings.clone();
    if at >= next.endpoints.len() {
        return true;
    }
    let gone = next.endpoints.remove(at);
    if next.connection.as_deref() == Some(gone.name.as_str()) {
        next.connection = None;
    }
    if !state.commit(next) {
        return false;
    }
    clean_unused_key(state, keyring, &gone);
    true
}

/// A keychain entry belongs to every model using the parsed endpoint base.
fn clean_unused_key(state: &mut State, keyring: Keyring, old: &EndpointSetting) {
    if old.provider == Wire::SparksmithAccount {
        return;
    }
    let (Ok(settings), Ok(endpoint)) = (&state.settings, old.endpoint()) else {
        return;
    };
    let shared = settings
        .endpoints
        .iter()
        .any(|e| e.endpoint().is_ok_and(|e| e.base() == endpoint.base()));
    if !shared && let Err(why) = (keyring.delete)(&endpoint) {
        state.refusal = Some(format!(
            "Connection settings saved. Remove the unused key for {} from the system keychain: {why}",
            endpoint.base()
        ));
    }
}

/// The agent form; whether it closed.
fn agent_form(
    ui: &mut egui::Ui,
    state: &mut State,
    settings: &AssistSettings,
    edit: &mut AgentEdit,
) -> bool {
    kit::form_heading(
        ui,
        if edit.at.is_some() {
            "Agent"
        } else {
            "New agent"
        },
    );
    kit::text_row(ui, "Name", &mut edit.draft.name);
    kit::text_row(ui, "Command", &mut edit.draft.command)
        .on_hover_text("The program, run without a shell");
    kit::multiline_row(ui, "Arguments", &mut edit.args, false)
        .on_hover_text("One argument per line");
    kit::multiline_row(ui, "Environment", &mut edit.env, false)
        .on_hover_text("NAME=value, one per line. No keys: the agent signs in itself");
    kit::hint(
        ui,
        "Nothing starts here: the chat starts the agent when you use it",
        "Sign in with the agent itself; its key never comes to this app.",
    );
    let mut close = false;
    kit::actions(ui, |ui| {
        if kit::primary(ui, "Save", true).clicked() {
            close = save_agent(state, settings, edit);
        }
        if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
            close = true;
        }
        if let Some(at) = edit.at
            && ui_kit::button(ui, "Remove", Button::Normal).clicked()
        {
            let mut next = settings.clone();
            if at < next.agents.len() {
                let gone = next.agents.remove(at);
                if next.connection.as_deref() == Some(gone.name.as_str()) {
                    next.connection = None;
                }
                close = state.commit(next);
            }
        }
    });
    close
}

fn save_agent(state: &mut State, settings: &AssistSettings, edit: &mut AgentEdit) -> bool {
    let mut draft = edit.draft.clone();
    draft.args = edit
        .args
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    draft.env.clear();
    for line in edit.env.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((name, value)) = line.split_once('=') else {
            state.refusal = Some(format!("Environment: {line:?} is not NAME=value"));
            return false;
        };
        draft.env.insert(name.trim().to_owned(), value.to_owned());
    }
    let mut next = settings.clone();
    match edit.at.and_then(|at| next.agents.get_mut(at)) {
        Some(slot) => {
            if next.connection.as_deref() == Some(slot.name.as_str()) {
                next.connection = Some(draft.name.clone());
            }
            *slot = draft;
        }
        None => next.agents.push(draft),
    }
    state.commit(next)
}

fn permissions(ui: &mut egui::Ui, state: &mut State, settings: &AssistSettings, shipped: &Shipped) {
    let mut p = settings.permissions_or(shipped);
    let before = p;
    let choices = rules();
    kit::choice_row(ui, "Edit the design", &mut p.edits, &choices);
    kit::choice_row(ui, "Read or write files", &mut p.files, &choices);
    kit::choice_row(ui, "Publish to a library", &mut p.publish_library, &choices);
    kit::choice_row(ui, "Move my view", &mut p.view, &choices);
    kit::hint(
        ui,
        "When asked: Allow once, Allow for this session, Always allow or Deny",
        "Always allow sets the choice here. Publishing a part into the open project never asks. Keys, endpoints and these permissions are yours alone: no assistant can read or change them.",
    );
    if p != before {
        let mut next = settings.clone();
        next.permissions = (p != shipped.permissions).then_some(p);
        state.commit(next);
    }
}

/// The person's own limits on model runs: off by default, so the chat can
/// build a whole board and a workflow finish; a budget a workflow of the
/// person's own declares is held within these when they are on.
fn limits(ui: &mut egui::Ui, state: &mut State, settings: &AssistSettings, shipped: &Shipped) {
    use workflow::{MAX_MINUTES, MAX_OUTPUT_TOKENS, MAX_REQUESTS, MAX_TOTAL_TOKENS};
    let mut on = settings.limits.is_some();
    if sc::toggle_row(
        ui,
        "Limit model runs",
        "Hold chat and workflow runs within your own request, token, and time limits",
        None,
        &mut on,
    ) {
        let mut next = settings.clone();
        next.limits = on.then_some(shipped.limits_start);
        state.commit(next);
        return;
    }
    let Some(mut l) = settings.limits else {
        kit::hint(
            ui,
            "No limit: a run goes on until it is done or you stop it",
            "The built-in workflows declare no budget; a workflow of your own may. Turn this on to hold every run, the chat's and the workflows', within your own limits.",
        );
        return;
    };
    let before = l;
    number_u32(ui, "Model requests", &mut l.requests, "", (1, MAX_REQUESTS));
    number_u64(
        ui,
        "Output tokens",
        &mut l.output_tokens,
        "",
        (1, MAX_OUTPUT_TOKENS),
    );
    number_u64(
        ui,
        "All tokens",
        &mut l.total_tokens,
        "",
        (1, MAX_TOTAL_TOKENS),
    );
    number_u32(ui, "Time", &mut l.minutes, "min", (1, MAX_MINUTES));
    kit::hint(
        ui,
        "A model run stops at the first of these it reaches",
        "All tokens counts prompt and output. A budget a workflow declares is held within these, never above. An agent's tokens are its own; its time still holds.",
    );
    if l != before {
        let mut next = settings.clone();
        next.limits = Some(l);
        state.commit(next);
    }
}

fn profiles(ui: &mut egui::Ui, state: &mut State) {
    if let Err(why) = &state.library {
        kit::refusal_wrapped(ui, why);
        return;
    }
    let folder = state.profile_folder();
    if let Some((name, mut text)) = state.profile.take() {
        kit::form_heading(ui, &format!("Profile {name}"));
        kit::multiline_row(ui, "Profile", &mut text, false);
        let mut close = false;
        kit::actions(ui, |ui| {
            if kit::primary(ui, "Save", folder.is_some()).clicked()
                && let Some(folder) = &folder
            {
                match stored::save_profile(folder, &name, &text) {
                    Ok(_) => {
                        state.refusal = None;
                        close = true;
                    }
                    Err(why) => state.refusal = Some(why.to_string()),
                }
            }
            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                close = true;
            }
            if ui_kit::button(ui, "Remove", Button::Normal)
                .on_hover_text("Delete your copy; a built-in profile of this name is used again")
                .clicked()
                && let Some(folder) = &folder
            {
                match stored::remove_profile(folder, &name) {
                    Ok(()) => close = true,
                    Err(why) => state.refusal = Some(why.to_string()),
                }
            }
        });
        kit::hint(
            ui,
            "Checked when you save; a profile that fails is never used",
            "A run uses the first of your profiles, then the built-in ones, that lists its model; else default.",
        );
        if close {
            state.reload_profiles();
        } else {
            state.profile = Some((name, text));
        }
        return;
    }
    let rows: Vec<(String, String, Option<&'static str>)> = state
        .profiles
        .iter()
        .map(|p| {
            let user = state
                .profiles
                .iter()
                .any(|q| q.name == p.name && q.source == ProfileSource::User);
            let (text, action) = match (&p.source, &p.profile) {
                (ProfileSource::BuiltIn, Ok(profile)) => (
                    format!("{} · built in{}", p.name, models(profile)),
                    (!user && folder.is_some()).then_some("Copy to edit"),
                ),
                (ProfileSource::User, Ok(profile)) => (
                    format!("{} · yours{}", p.name, models(profile)),
                    Some("Edit"),
                ),
                (_, Err(why)) => (format!("{} · not used: {why}", p.name), Some("Edit")),
            };
            (p.name.clone(), text, action)
        })
        .collect();
    let max = if state.show_all.contains("profiles") {
        rows.len()
    } else {
        kit::LIST_MAX_ROWS
    };
    let mut clicked = None;
    let shown = kit::list_frame(ui, rows.len(), max, |ui, index| {
        if let Some((name, text, action)) = rows.get(index)
            && kit::summary_row_wrapped(ui, text, *action)
        {
            clicked = Some((name.clone(), *action));
        }
    });
    if shown.show_all {
        state.show_all.insert("profiles");
    }
    let (Some((name, action)), Some(folder)) = (clicked, folder) else {
        return;
    };
    let opened = match (action, &state.library) {
        (Some("Copy to edit"), Ok(library)) => library
            .copy_to_user(&name, &folder)
            .map_err(|e| e.to_string())
            .and_then(|path| std::fs::read_to_string(path).map_err(|e| e.to_string())),
        _ => {
            std::fs::read_to_string(folder.join(format!("{name}.json"))).map_err(|e| e.to_string())
        }
    };
    match opened {
        Ok(text) => {
            state.profile = Some((name, text));
            state.reload_profiles();
        }
        Err(why) => state.refusal = Some(why),
    }
}

fn models(profile: &sparksmith_assist::profile::RunProfile) -> String {
    if profile.models.is_empty() {
        String::new()
    } else {
        format!(" · for {}", profile.models.join(", "))
    }
}

#[path = "settings_plugins.rs"]
mod plugins_page;

#[path = "settings_reasoning.rs"]
mod reasoning_page;

#[cfg(test)]
#[path = "settings_ai_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
mod track_d_keychain_tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static BYOK_PROBES: Cell<usize> = const { Cell::new(0) };
        static ACCOUNT_PROBES: Cell<usize> = const { Cell::new(0) };
    }

    fn count_byok(_: &Endpoint) -> bool {
        BYOK_PROBES.with(|c| c.set(c.get() + 1));
        false
    }
    fn count_account(_: &str) -> bool {
        ACCOUNT_PROBES.with(|c| c.set(c.get() + 1));
        true
    }
    fn reset_probes() {
        BYOK_PROBES.with(|c| c.set(0));
        ACCOUNT_PROBES.with(|c| c.set(0));
    }
    fn byok_probes() -> usize {
        BYOK_PROBES.with(Cell::get)
    }
    fn account_probes() -> usize {
        ACCOUNT_PROBES.with(Cell::get)
    }
    fn noop_store(_: &Endpoint, _: &Secret) -> Result<(), String> {
        Ok(())
    }
    fn noop_delete(_: &Endpoint) -> Result<bool, String> {
        Ok(false)
    }

    const COUNTING_KEYRING: Keyring = Keyring {
        has: count_byok,
        store: noop_store,
        delete: noop_delete,
        has_account: count_account,
    };

    #[test]
    fn sparksmith_account_readiness_never_probes_byok_and_checks_account_once() {
        reset_probes();

        // Even if a stale BYOK endpoint exists in `endpoints`, when `connection`
        // is None and the user is signed into Sparksmith Account, Sparksmith AI
        // is selected, BYOK keychain is NEVER probed, and has_account runs once.
        let settings = AssistSettings {
            endpoints: vec![EndpointSetting {
                harness_profile: None,
                name: "Anthropic".into(),
                provider: Wire::Anthropic,
                base_url: "https://api.anthropic.com".into(),
                model: "claude-sonnet-4-5".into(),
                timeout_minutes: None,
                capabilities: None,
                reasoning: None,
                thinking_budget: None,
            }],
            connection: None,
            ..AssistSettings::default()
        };
        let chosen = effective_run_endpoint(
            &settings,
            COUNTING_KEYRING,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
        );
        assert_eq!(
            chosen.as_ref().map(|e| e.provider),
            Some(Wire::SparksmithAccount),
            "signed-in account must prefer Sparksmith AI over unselected BYOK"
        );
        assert_eq!(byok_probes(), 0);

        reset_probes();
        let ready = readiness_for(
            &settings,
            COUNTING_KEYRING,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
        );
        assert!(ready.is_ok(), "readiness failed: {ready:?}");
        assert_eq!(
            byok_probes(),
            0,
            "BYOK keychain must never be probed for SparksmithAccount"
        );
        assert_eq!(
            account_probes(),
            1,
            "readiness_for must query has_account at most once"
        );
    }

    #[test]
    fn known_signed_in_and_explicit_sparksmith_account_never_probe_byok() {
        reset_probes();

        // 1. When host already knows the user is signed in (`known_signed_in = true`),
        // neither BYOK (`sparksmith-llm`) nor `has_account` needs to be probed.
        let stale_byok = AssistSettings {
            endpoints: vec![EndpointSetting {
                harness_profile: None,
                name: "Anthropic".into(),
                provider: Wire::Anthropic,
                base_url: "https://api.anthropic.com".into(),
                model: "claude-sonnet-4-5".into(),
                timeout_minutes: None,
                capabilities: None,
                reasoning: None,
                thinking_budget: None,
            }],
            connection: None,
            ..AssistSettings::default()
        };
        let chosen = effective_run_endpoint_with_signed_in(
            &stale_byok,
            COUNTING_KEYRING,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
            true,
        );
        assert_eq!(
            chosen.as_ref().map(|e| e.provider),
            Some(Wire::SparksmithAccount)
        );
        let ready = readiness_for_with_signed_in(
            &stale_byok,
            COUNTING_KEYRING,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
            true,
        );
        assert!(ready.is_ok(), "readiness failed: {ready:?}");
        assert_eq!(byok_probes(), 0);
        assert_eq!(account_probes(), 0);

        // 2. Explicit `Wire::SparksmithAccount` connection also never probes BYOK.
        let explicit_ss = AssistSettings {
            endpoints: vec![EndpointSetting {
                harness_profile: None,
                name: "Sparksmith account".into(),
                provider: Wire::SparksmithAccount,
                base_url: "https://ai.sparksmith.io/v1".into(),
                model: "auto".into(),
                timeout_minutes: None,
                capabilities: None,
                reasoning: None,
                thinking_budget: None,
            }],
            connection: Some("Sparksmith account".into()),
            ..AssistSettings::default()
        };
        let ready_explicit = readiness_for_with_signed_in(
            &explicit_ss,
            COUNTING_KEYRING,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
            true,
        );
        assert!(
            ready_explicit.is_ok(),
            "readiness failed: {ready_explicit:?}"
        );
        assert_eq!(byok_probes(), 0);
        assert_eq!(account_probes(), 0);

        // 3. Opening Settings › AI (`Quick::read`) while signed in defaults to
        // SparksmithAccount and never probes BYOK keychain entries.
        let Ok(shipped) = Shipped::locate() else {
            return;
        };
        let state = State::read(None);
        let quick = Quick::read(&state, &stale_byok, &shipped, COUNTING_KEYRING, true, None);
        assert_eq!(quick.draft.provider, Wire::SparksmithAccount);
        assert_eq!(
            byok_probes(),
            0,
            "Quick::read while signed in must not probe BYOK keychain"
        );
    }

    #[test]
    fn aut01a_relaxing_mode_stays_pending_until_confirmed_and_guards_signed_out_and_offline() {
        use sparksmith_assist::model::AiPrivacyMode;

        let mut page = AiPage::default();
        page.set_ai_preferences(Some(account::AccountAiPreferences {
            ai_mode: AiPrivacyMode::EuSovereign,
            plan_locked_sovereign: false,
            allowed_modes: vec!["eu-sovereign".into(), "eu-hybrid".into(), "frontier".into()],
        }));

        // 1. Relaxing EU Sovereign -> Frontier must NOT display Frontier as active
        //    before Hub confirms; stricter mode stays active while `saving_ai_mode`
        //    records the pending request.
        page.apply_ai_mode_selection(AiPrivacyMode::Frontier, true);
        assert_eq!(
            page.shown_ai_mode(),
            Some(AiPrivacyMode::EuSovereign),
            "relaxing ai_mode must keep stricter mode displayed until Hub confirms"
        );
        assert_eq!(page.saving_ai_mode(), Some(AiPrivacyMode::Frontier));
        assert_eq!(page.take_ai_mode_change(), Some(AiPrivacyMode::Frontier));
        assert!(page.ai_mode_error().is_none());

        // 2. If Hub fails (e.g. network error), active mode stays EU Sovereign,
        //    pending clears, and an explicit error is shown.
        page.restore_ai_mode_after_error(
            AiPrivacyMode::EuSovereign,
            "Could not save AI mode: offline".into(),
        );
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.saving_ai_mode(), None);
        assert_eq!(
            page.ai_mode_error(),
            Some("Could not save AI mode: offline")
        );

        // 3. Relaxing EU Sovereign -> EU Hybrid while Hub is unavailable (`ai_preferences_unavailable`)
        //    clears pending and shows an explicit offline error without relaxing displayed mode.
        page.apply_ai_mode_selection(AiPrivacyMode::EuHybrid, true);
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.saving_ai_mode(), Some(AiPrivacyMode::EuHybrid));
        assert_eq!(page.take_ai_mode_change(), Some(AiPrivacyMode::EuHybrid));
        page.ai_preferences_unavailable();
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.saving_ai_mode(), None);
        assert!(
            page.ai_mode_error()
                .is_some_and(|e| e.contains("EU Hybrid") && e.contains("unavailable")),
            "expected unavailable error, got: {:?}",
            page.ai_mode_error()
        );

        // 4. Clicking back to active stricter mode cancels a pending relaxing save.
        page.apply_ai_mode_selection(AiPrivacyMode::Frontier, true);
        assert_eq!(page.saving_ai_mode(), Some(AiPrivacyMode::Frontier));
        let _ = page.take_ai_mode_change();
        page.apply_ai_mode_selection(AiPrivacyMode::EuSovereign, true);
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.saving_ai_mode(), None);
        assert_eq!(page.take_ai_mode_change(), Some(AiPrivacyMode::EuSovereign));

        // 5. Once Hub confirms via `set_ai_preferences`, the relaxed mode becomes active.
        page.apply_ai_mode_selection(AiPrivacyMode::Frontier, true);
        let _ = page.take_ai_mode_change();
        page.set_ai_preferences(Some(account::AccountAiPreferences {
            ai_mode: AiPrivacyMode::Frontier,
            plan_locked_sovereign: false,
            allowed_modes: vec!["eu-sovereign".into(), "eu-hybrid".into(), "frontier".into()],
        }));
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::Frontier));
        assert_eq!(page.saving_ai_mode(), None);
        assert!(page.ai_mode_error().is_none());

        // 6. Tightening Frontier -> EU Sovereign STILL applies locally immediately,
        //    and rolls back cleanly on error.
        page.apply_ai_mode_selection(AiPrivacyMode::EuSovereign, true);
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.saving_ai_mode(), Some(AiPrivacyMode::EuSovereign));
        assert_eq!(page.take_ai_mode_change(), Some(AiPrivacyMode::EuSovereign));
        page.restore_ai_mode_after_error(
            AiPrivacyMode::Frontier,
            "Could not save AI mode: 503".into(),
        );
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::Frontier));
        assert_eq!(page.saving_ai_mode(), None);

        // 7. Signed-out clicks must never mutate displayed mode or enqueue a Hub request.
        page.apply_ai_mode_selection(AiPrivacyMode::EuSovereign, false);
        assert_eq!(page.shown_ai_mode(), Some(AiPrivacyMode::Frontier));
        assert_eq!(page.saving_ai_mode(), None);
        assert_eq!(page.take_ai_mode_change(), None);
        assert!(
            page.ai_mode_error().is_some_and(|e| e.contains("Sign in")),
            "expected sign-in error, got: {:?}",
            page.ai_mode_error()
        );
    }
}
