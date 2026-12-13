//! Settings › AI as stored: the connections (model endpoints and ACP
//! agents), the permissions per kind of action, a model run's limits and
//! which connection the assistant uses (`docs/assistant-panel.md` §6).
//! There are no per-turn caps on edits or calls (founder, 16 November).
//!
//! A person's settings are `<config>/assist/settings.json`, apart from the
//! app's `settings.json`, so no entry that reads or writes general settings
//! reaches them: keys, endpoints, permissions and grants are Never-class.
//! What Settings › AI starts with (permissions, limits and the endpoint and
//! agent presets) ships in the library's `assist/settings.json`; the code
//! assumes none of it. A key is never in either file: it lives in the
//! system keychain under the endpoint's base URL ([`crate::model::keys`]).
//!
//! An agent is configuration only here: a command, its arguments and its
//! environment, run without a shell when the chat starts it. Its sign-in
//! is its own, so a variable that would carry a key is refused.
//!
//! Run profiles stay files in `<config>/assist-profiles/`
//! ([`crate::profile`]); [`profiles`] lists them beside the built-in ones
//! and [`save_profile`] checks one before it replaces the file.
use crate::http::Silence;
use crate::model::{Budget, Endpoint, ModelProfile, OutputLimits, Provider};
use crate::profile::{AssistLibrary, RunProfile};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sparksmith_io::shipped::{Shelf, ShippedLibrary};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The one format of both settings files until the first release.
pub const SETTINGS_FORMAT: u32 = 1;
/// The file's name in the user's `<config>/assist/` and the library's
/// `assist/`.
pub const SETTINGS_FILE: &str = "settings.json";
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Endpoints, agents and presets of each kind kept.
pub const MAX_CONNECTIONS: usize = 32;
/// Characters of a connection's name.
pub const MAX_NAME: usize = 64;
/// Bytes of a model id.
pub const MAX_MODEL: usize = 200;
/// Bytes of a command, an argument or a variable's value.
pub const MAX_TEXT: usize = 4096;
/// Arguments of one agent.
pub const MAX_ARGS: usize = 64;
/// Environment variables of one agent.
pub const MAX_ENV: usize = 64;
/// The context a model may declare, in tokens.
pub const CONTEXT_RANGE: std::ops::RangeInclusive<u64> = 2_048..=10_000_000;
/// Output tokens one request may be declared to take.
pub const OUTPUT_RANGE: std::ops::RangeInclusive<u32> = 256..=1_000_000;
/// Parts of a variable name that mean it carries a key.
const SECRET_WORDS: &[&str] = &["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"];

/// Seconds a request may be let hear nothing.
pub const SECONDS_RANGE: std::ops::RangeInclusive<u32> = 1..=24 * 60 * 60;
/// Minutes a model's reply may be let hear nothing.
pub const MINUTES_RANGE: std::ops::RangeInclusive<u32> = 1..=24 * 60;
/// Where the person sets a connection's own wait.
const REPLY_SET_IN: &str =
    "Settings › AI › Advanced (the connection's “When the model sends nothing”)";
/// Where the person sets the others.
const NETWORK_SET_IN: &str = "Settings › Network";

/// How long a request may hear nothing before it is given up, in its
/// field's unit: a number, or `"no_limit"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Wait {
    Limit(u32),
    Never(Never),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Never {
    NoLimit,
}

impl Wait {
    pub const NO_LIMIT: Self = Self::Never(Never::NoLimit);

    /// As a request takes it: units of `unit` seconds, set in `set_in`.
    fn silence(self, unit: u64, set_in: &'static str) -> Silence {
        Silence {
            after: match self {
                Self::Limit(n) => Some(Duration::from_secs(u64::from(n).saturating_mul(unit))),
                Self::Never(_) => None,
            },
            set_in,
        }
    }

    fn within(self, range: &std::ops::RangeInclusive<u32>) -> bool {
        match self {
            Self::Limit(n) => range.contains(&n),
            Self::Never(_) => true,
        }
    }
}

/// How long, in seconds, each kind of request but a model's reply may hear
/// nothing before it is given up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// A search of the online library.
    pub search: Wait,
    /// Its index and the index's shards.
    pub index: Wait,
    /// A part's data.
    pub download: Wait,
    /// The account and the sign-in's requests.
    pub account: Wait,
    /// Telling the registry of a sign-out.
    pub sign_out: Wait,
    /// Counting a prompt's tokens.
    pub count: Wait,
    /// Test connection.
    pub check: Wait,
}

impl Network {
    /// No limits: what a client has before it is given the person's.
    pub const NO_LIMITS: Self = Self {
        search: Wait::NO_LIMIT,
        index: Wait::NO_LIMIT,
        download: Wait::NO_LIMIT,
        account: Wait::NO_LIMIT,
        sign_out: Wait::NO_LIMIT,
        count: Wait::NO_LIMIT,
        check: Wait::NO_LIMIT,
    };

    /// One of these waits, as a request takes it.
    pub fn silence(wait: Wait) -> Silence {
        wait.silence(1, NETWORK_SET_IN)
    }

    fn check(&self) -> std::result::Result<(), String> {
        let Self {
            search,
            index,
            download,
            account,
            sign_out,
            count,
            check,
        } = self;
        for (name, wait) in [
            ("search", search),
            ("index", index),
            ("download", download),
            ("account", account),
            ("sign_out", sign_out),
            ("count", count),
            ("check", check),
        ] {
            if !wait.within(&SECONDS_RANGE) {
                return Err(format!(
                    "network {name}: the wait must be {} to {} seconds, or no_limit",
                    SECONDS_RANGE.start(),
                    SECONDS_RANGE.end()
                ));
            }
        }
        Ok(())
    }
}

/// The person's network waits, kept in `config`, over the shipped ones.
/// A settings file that cannot be read leaves the shipped ones.
pub fn network(config: Option<&Path>) -> Result<Network> {
    let shipped = Shipped::locate()?;
    let own = config
        .and_then(|config| read(&user_file(config)).ok())
        .and_then(|settings| settings.network);
    Ok(own.unwrap_or(shipped.network))
}

/// Which wire format an endpoint speaks, as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    /// Anthropic Messages.
    Anthropic,
    /// OpenAI-compatible chat completions.
    Openai,
    /// Built-in Sparksmith account relay (signed-in bearer token, prepaid credits).
    SparksmithAccount,
}

impl Wire {
    pub fn provider(self) -> Provider {
        match self {
            Self::Anthropic => Provider::Anthropic,
            Self::Openai => Provider::OpenAiCompatible,
            Self::SparksmithAccount => Provider::SparksmithAccount,
        }
    }
}

/// What a model on an OpenAI-compatible endpoint can do, as declared.
/// The Messages API declares its own ([`ModelProfile::anthropic`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub tool_calling: bool,
    pub vision: bool,
    /// "Reads PDFs itself", which earlier versions wrote: datasheets are
    /// read on this computer whatever the model, so a saved file's value is
    /// read and dropped, never written.
    #[serde(default, rename = "native_pdf", skip_serializing)]
    pub dropped_native_pdf: Option<serde::de::IgnoredAny>,
    /// What the server gives this model, not what the weights could take.
    pub context_tokens: u64,
    /// Output tokens a request; none: from the context
    /// ([`OutputLimits::for_context`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
}

/// One model endpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSetting {
    pub name: String,
    pub provider: Wire,
    /// The API's base URL; the keychain keeps its key under it.
    pub base_url: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_profile: Option<String>,
    /// Minutes the model may send nothing before a request is given up;
    /// none: the shipped wait of such a connection ([`Shipped::reply_wait`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_minutes: Option<Wait>,
    /// What the model can do, declared; an OpenAI-compatible endpoint
    /// needs it, and the Messages API declares its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Declared>,
    /// How a request's reasoning level reaches this server, and the level a
    /// request gets when the harness names none (Settings › AI); none:
    /// what such a connection has always sent (the Messages API's thinking
    /// at high effort, nothing to an OpenAI-compatible server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<crate::model::reasoning::ReasoningSetting>,
    /// Optional per-request output & thinking/reasoning token cap for
    /// sovereign or tier-1 endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<crate::model::ThinkingBudget>,
}

/// A connection's wait, as a request takes it.
fn reply_silence(wait: Wait) -> Silence {
    wait.silence(60, REPLY_SET_IN)
}

impl EndpointSetting {
    /// The checked base URL.
    pub fn endpoint(&self) -> Result<Endpoint> {
        Endpoint::parse(&self.base_url)
    }

    /// The model as a run takes it: the Messages API's own capabilities,
    /// the built-in Sparksmith account relay's capabilities, or what was
    /// declared for an OpenAI-compatible one.
    pub fn model_profile(&self) -> Result<ModelProfile> {
        let model = self.model.trim();
        let mut profile = match self.provider {
            Wire::Anthropic => ModelProfile::anthropic(model),
            Wire::SparksmithAccount => ModelProfile::sparksmith_account(model),
            Wire::Openai => {
                let Some(c) = &self.capabilities else {
                    return Err(Error::Config(format!(
                        "endpoint {}: declare what the model can do",
                        self.name
                    )));
                };
                let mut p = ModelProfile::openai_compatible(model, c.context_tokens);
                p.capabilities.tool_calling = c.tool_calling;
                p.capabilities.vision = c.vision;
                if let Some(out) = c.output_tokens {
                    let from_context = OutputLimits::for_context(c.context_tokens);
                    p.output = OutputLimits {
                        per_request: out,
                        after_cut: from_context.after_cut.max(out),
                    };
                }
                p
            }
        };
        profile.harness_profile.clone_from(&self.harness_profile);
        if let Some(reasoning) = &self.reasoning {
            profile.reasoning = reasoning.clone();
        }
        if let Some(budget) = self.thinking_budget {
            profile.thinking_budget = budget;
        }
        if let Some(wait) = self.timeout_minutes {
            profile.silence = reply_silence(wait);
        }
        Ok(profile)
    }

    /// [`Self::model_profile`] with the waits of `shipped` and `network`.
    pub fn waiting_profile(&self, shipped: &Shipped, network: &Network) -> Result<ModelProfile> {
        let mut profile = self.model_profile()?;
        if self.timeout_minutes.is_none() {
            let local = self.endpoint()?.is_loopback();
            profile.silence = reply_silence(shipped.reply_wait(self.provider, local));
        }
        profile.count_silence = Network::silence(network.count);
        Ok(profile)
    }

    /// One line: the model and where its requests go.
    pub fn summary(&self) -> String {
        let place = self.endpoint().map_or("an invalid URL", |e| e.location());
        format!("{} · {}", self.model.trim(), place)
    }

    fn check(&self) -> std::result::Result<(), String> {
        check_name(&self.name)?;
        if self
            .harness_profile
            .as_deref()
            .is_some_and(|name| !crate::profile::valid_name(name))
        {
            return Err("harness_profile: invalid harness profile name".into());
        }
        self.endpoint().map_err(|e| e.to_string())?;
        let model = self.model.trim();
        let empty_ok = self.provider == Wire::SparksmithAccount;
        if (!empty_ok && model.is_empty())
            || model.len() > MAX_MODEL
            || model.chars().any(char::is_control)
        {
            return Err(format!(
                "endpoint {}: give the model id, at most {MAX_MODEL} bytes",
                self.name
            ));
        }
        if self
            .timeout_minutes
            .is_some_and(|wait| !wait.within(&MINUTES_RANGE))
        {
            return Err(format!(
                "endpoint {}: the wait for the model must be {} to {} minutes, or no_limit",
                self.name,
                MINUTES_RANGE.start(),
                MINUTES_RANGE.end()
            ));
        }
        if let Some(r) = &self.reasoning {
            use crate::model::reasoning::ReasoningControl as C;
            r.check()
                .map_err(|why| format!("endpoint {}: {why}", self.name))?;
            let fits = matches!(
                (self.provider, &r.control),
                (_, C::None | C::Custom { .. })
                    | (Wire::Anthropic, C::Anthropic)
                    | (Wire::Openai, C::Effort { .. } | C::TemplateFlag { .. })
                    | (Wire::SparksmithAccount, C::Effort { .. })
            );
            if !fits {
                return Err(format!(
                    "endpoint {}: that reasoning control is not for this kind of server",
                    self.name
                ));
            }
        }
        if let Some(budget) = &self.thinking_budget {
            budget
                .check()
                .map_err(|why| format!("endpoint {}: {why}", self.name))?;
        }
        let Some(c) = &self.capabilities else {
            return match self.provider {
                Wire::Anthropic | Wire::SparksmithAccount => Ok(()),
                Wire::Openai => Err(format!(
                    "endpoint {}: declare what the model can do",
                    self.name
                )),
            };
        };
        if !CONTEXT_RANGE.contains(&c.context_tokens) {
            return Err(format!(
                "endpoint {}: the context must be {} to {} tokens",
                self.name,
                CONTEXT_RANGE.start(),
                CONTEXT_RANGE.end()
            ));
        }
        if c.output_tokens.is_some_and(|o| !OUTPUT_RANGE.contains(&o)) {
            return Err(format!(
                "endpoint {}: the output limit must be {} to {} tokens",
                self.name,
                OUTPUT_RANGE.start(),
                OUTPUT_RANGE.end()
            ));
        }
        Ok(())
    }
}

/// One ACP agent: what the chat runs, without a shell, when it starts it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSetting {
    pub name: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl AgentSetting {
    /// One line: the command as it runs.
    pub fn summary(&self) -> String {
        std::iter::once(self.command.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn check(&self) -> std::result::Result<(), String> {
        check_name(&self.name)?;
        let plain = |text: &str| text.len() <= MAX_TEXT && !text.chars().any(char::is_control);
        if self.command.trim().is_empty() || !plain(&self.command) {
            return Err(format!(
                "agent {}: give the command, at most {MAX_TEXT} bytes",
                self.name
            ));
        }
        if self.args.len() > MAX_ARGS || !self.args.iter().all(|a| plain(a)) {
            return Err(format!(
                "agent {}: at most {MAX_ARGS} arguments of at most {MAX_TEXT} bytes",
                self.name
            ));
        }
        if self.env.len() > MAX_ENV {
            return Err(format!(
                "agent {}: at most {MAX_ENV} environment variables",
                self.name
            ));
        }
        for (name, value) in &self.env {
            if !env_name(name) || !plain(value) {
                return Err(format!(
                    "agent {}: {name:?} is not a variable name (A–Z, 0–9, _) with a value of at most {MAX_TEXT} bytes",
                    self.name
                ));
            }
            let upper = name.to_ascii_uppercase();
            if SECRET_WORDS.iter().any(|w| upper.contains(w)) {
                return Err(format!(
                    "agent {}: {name} would keep a key in a file; sign in with the agent itself",
                    self.name
                ));
            }
        }
        Ok(())
    }
}

fn env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_name(name: &str) -> std::result::Result<(), String> {
    if name.trim().is_empty()
        || name.trim() != name
        || name.chars().count() > MAX_NAME
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "name {name:?}: 1–{MAX_NAME} characters, without spaces at either end"
        ));
    }
    Ok(())
}

/// What happens when an assistant wants to do one kind of action. The
/// ask itself offers Allow once, Allow for this session, Always allow
/// (which sets [`Rule::Always`] here) and Deny.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Ask each time.
    Ask,
    /// Ask the first time in a session; allowed after that.
    Session,
    /// Allowed without asking.
    Always,
    /// Refused without asking.
    Deny,
}

/// The rule for each kind of action an assistant may take. Publishing a
/// part into the open project needs no asking; publishing to a library
/// follows [`Self::publish_library`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    /// Changing the open design.
    pub edits: Rule,
    /// Reading or writing files outside the project.
    pub files: Rule,
    /// Publishing to a library.
    pub publish_library: Rule,
    /// Moving the person's view (selection, camera, opening an editor).
    pub view: Rule,
}

/// Limits the person may set on every model run, hosted or local. Unset
/// by default, so a run goes on until it is done or stopped; the budget a
/// workflow declares ([`crate::workflow::Budget`]) is held within these
/// when set. There are no per-turn caps on edits or calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub requests: u32,
    pub output_tokens: u64,
    /// Prompt plus output tokens.
    pub total_tokens: u64,
    pub minutes: u32,
}

impl Limits {
    pub fn check(&self) -> std::result::Result<(), String> {
        use crate::workflow::{MAX_MINUTES, MAX_OUTPUT_TOKENS, MAX_REQUESTS, MAX_TOTAL_TOKENS};
        let bad = |what: &str, top: String| Err(format!("limits: {what} must be 1 to {top}"));
        if !(1..=MAX_REQUESTS).contains(&self.requests) {
            return bad("model requests", MAX_REQUESTS.to_string());
        }
        if !(1..=MAX_OUTPUT_TOKENS).contains(&self.output_tokens) {
            return bad("output tokens", MAX_OUTPUT_TOKENS.to_string());
        }
        if !(1..=MAX_TOTAL_TOKENS).contains(&self.total_tokens) {
            return bad("prompt plus output tokens", MAX_TOTAL_TOKENS.to_string());
        }
        if !(1..=MAX_MINUTES).contains(&self.minutes) {
            return bad("minutes", MAX_MINUTES.to_string());
        }
        Ok(())
    }

    /// These limits as a run's.
    fn budget(&self) -> Budget {
        Budget {
            max_requests: Some(self.requests),
            max_output_tokens: Some(self.output_tokens),
            max_total_tokens: Some(self.total_tokens),
            max_duration: Some(Duration::from_secs(u64::from(self.minutes) * 60)),
        }
    }
}

/// A model run's limits: the person's, or none. A workflow run is held
/// within these and its workflow's own budget
/// ([`crate::workflow::runner::budget`]).
pub fn run_budget(limits: Option<&Limits>) -> Budget {
    limits.map(Limits::budget).unwrap_or_default()
}

/// The most steps a plugin run takes unless the person sets another. The
/// largest runs measured on 5 December 2026 took 99 (part design, the m2f
/// run) and 41 (the KiCad import of the 60-part board).
pub const PLUGIN_STEPS: u64 = 10_000;
/// The steps the person may set: from about the largest run measured to a
/// hundred times the default.
pub const PLUGIN_STEPS_RANGE: (u64, u64) = (100, 1_000_000);
/// The most MiB of content (replies, answers, files read, as JSON) a plugin
/// run keeps unless the person sets another. The largest measured: 0.94 MB
/// (part design, the m2f run) and 0.71 MB (the 60-part KiCad import).
pub const PLUGIN_CONTENT_MIB: u64 = 64;
/// The MiB the person may set: from about the largest run measured to
/// 1 GiB, which a run holds in memory.
pub const PLUGIN_CONTENT_MIB_RANGE: (u64, u64) = (1, 1024);
/// Plugins with limits of the person's own kept.
pub const MAX_PLUGIN_LIMITS: usize = 256;

/// The limits of one plugin's runs (Settings › Plugins): the person's, by
/// the plugin's id. A plugin never sets them: neither its manifest nor its
/// harness policies reach them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginLimits {
    /// The most steps one run takes; past them it ends failed, naming the
    /// limit.
    pub steps: u64,
    /// The most MiB of content one run keeps; past them it ends failed,
    /// naming the limit.
    pub content_mib: u64,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            steps: PLUGIN_STEPS,
            content_mib: PLUGIN_CONTENT_MIB,
        }
    }
}

impl PluginLimits {
    pub fn check(&self) -> std::result::Result<(), String> {
        let ((s0, s1), (c0, c1)) = (PLUGIN_STEPS_RANGE, PLUGIN_CONTENT_MIB_RANGE);
        if !(s0..=s1).contains(&self.steps) {
            return Err(format!("a plugin's steps must be {s0} to {s1}"));
        }
        if !(c0..=c1).contains(&self.content_mib) {
            return Err(format!("a plugin's content must be {c0} to {c1} MiB"));
        }
        Ok(())
    }

    /// The content limit in bytes.
    pub fn content_bytes(&self) -> u64 {
        self.content_mib.saturating_mul(1024 * 1024)
    }
}

/// A person's Settings › AI and Settings › Plugins, as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistSettings {
    pub format: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<EndpointSetting>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentSetting>,
    /// The connection the assistant uses, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// None: the shipped ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
    /// None: no limits of the person's own ([`run_budget`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    /// None: the shipped ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    /// Plugin run limits the person set, by plugin id (Settings ›
    /// Plugins); a plugin not here runs under [`PluginLimits::default`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, PluginLimits>,
    /// Opt-in AI improvement & diagnostics telemetry for `ai.sparksmith.io`
    /// (OFF by default; always suppressed when an NDA / EU Sovereign project lock is active).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extended_telemetry: bool,
}

impl Default for AssistSettings {
    fn default() -> Self {
        Self {
            format: SETTINGS_FORMAT,
            endpoints: Vec::new(),
            agents: Vec::new(),
            connection: None,
            permissions: None,
            limits: None,
            network: None,
            plugins: BTreeMap::new(),
            extended_telemetry: false,
        }
    }
}

impl AssistSettings {
    /// Every rule the file keeps; the first broken one, named.
    pub fn check(&self) -> std::result::Result<(), String> {
        if self.format != SETTINGS_FORMAT {
            return Err(format!(
                "format {} is not supported (this version reads format {SETTINGS_FORMAT})",
                self.format
            ));
        }
        if self.endpoints.len() > MAX_CONNECTIONS || self.agents.len() > MAX_CONNECTIONS {
            return Err(format!(
                "at most {MAX_CONNECTIONS} endpoints and {MAX_CONNECTIONS} agents"
            ));
        }
        let mut names = BTreeSet::new();
        for name in self.names() {
            if !names.insert(name) {
                return Err(format!("two connections are named {name}"));
            }
        }
        for e in &self.endpoints {
            e.check()?;
        }
        for a in &self.agents {
            a.check()?;
        }
        if let Some(name) = &self.connection
            && !names.contains(name.as_str())
        {
            return Err(format!("the assistant uses {name}, which is not set up"));
        }
        if let Some(limits) = &self.limits {
            limits.check()?;
        }
        if let Some(network) = &self.network {
            network.check()?;
        }
        if self.plugins.len() > MAX_PLUGIN_LIMITS {
            return Err(format!(
                "limits of at most {MAX_PLUGIN_LIMITS} plugins are kept"
            ));
        }
        for (id, limits) in &self.plugins {
            if !crate::workflow::valid_workflow_id(id) {
                return Err(format!("{id:?} is not a plugin id"));
            }
            limits.check().map_err(|why| format!("{id}: {why}"))?;
        }
        Ok(())
    }

    /// Every connection's name, endpoints first.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.endpoints
            .iter()
            .map(|e| e.name.as_str())
            .chain(self.agents.iter().map(|a| a.name.as_str()))
    }

    /// The endpoint a model run uses: the assistant's connection when it
    /// is an endpoint, else the first endpoint.
    pub fn run_endpoint(&self) -> Option<&EndpointSetting> {
        self.connection
            .as_deref()
            .and_then(|name| self.endpoints.iter().find(|e| e.name == name))
            .or_else(|| self.endpoints.first())
    }

    pub fn network_or(&self, shipped: &Shipped) -> Network {
        self.network.unwrap_or(shipped.network)
    }

    pub fn permissions_or(&self, shipped: &Shipped) -> Permissions {
        self.permissions.unwrap_or(shipped.permissions)
    }

    /// The limits plugin `id` runs under: the person's, else the default.
    pub fn plugin_limits(&self, id: &str) -> PluginLimits {
        self.plugins.get(id).copied().unwrap_or_default()
    }

    /// A name for a new connection from `base` not taken yet.
    pub fn free_name(&self, base: &str) -> String {
        let taken: BTreeSet<&str> = self.names().collect();
        if !taken.contains(base) {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|name| !taken.contains(name.as_str()))
            .unwrap_or_else(|| base.to_owned())
    }
}

/// The user's settings file under their config folder.
pub fn user_file(config: &Path) -> PathBuf {
    config.join("assist").join(SETTINGS_FILE)
}

/// Read the settings at `path`; a file that is not there is the empty
/// settings. One that can't be read or checked is refused, naming it, so
/// nothing saves over it by mistake.
pub fn read(path: &Path) -> Result<AssistSettings> {
    let origin = path.display();
    let text = match read_bounded(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AssistSettings::default()),
        Err(e) => return Err(Error::Config(format!("{origin}: {e}"))),
    };
    let settings: AssistSettings =
        serde_json::from_str(&text).map_err(|e| Error::Config(format!("{origin}: {e}")))?;
    settings
        .check()
        .map_err(|why| Error::Config(format!("{origin}: {why}")))?;
    Ok(settings)
}

/// Check `settings` and replace the file at `path` atomically.
pub fn write(path: &Path, settings: &AssistSettings) -> Result<()> {
    settings.check().map_err(Error::Config)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(settings)? + "\n";
    sparksmith_io::persistence::atomic_write(path, text.as_bytes())
        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))
}

fn read_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(std::io::Error::other(format!(
            "larger than {MAX_FILE_BYTES} bytes"
        )));
    }
    Ok(text)
}

/// A preset for a new endpoint: a template the person edits.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointPreset {
    pub title: String,
    /// An empty model is the shipped default model.
    pub endpoint: EndpointSetting,
}

/// A preset for a new agent: a template the person edits; nothing is
/// probed or detected.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPreset {
    pub title: String,
    pub agent: AgentSetting,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShippedFile {
    format: u32,
    #[serde(default, rename = "about")]
    _about: String,
    permissions: Permissions,
    limits_start: Limits,
    network: Network,
    endpoint_presets: Vec<EndpointPreset>,
    agent_presets: Vec<AgentPreset>,
    #[serde(default, rename = "sources")]
    _sources: serde_json::Map<String, serde_json::Value>,
}

/// What Settings › AI starts with, from the library's
/// `assist/settings.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct Shipped {
    pub permissions: Permissions,
    /// The values the limits start from when the person turns them on.
    pub limits_start: Limits,
    pub network: Network,
    pub endpoint_presets: Vec<EndpointPreset>,
    pub agent_presets: Vec<AgentPreset>,
}

impl Shipped {
    pub fn locate() -> Result<Self> {
        let shipped = ShippedLibrary::locate().map_err(|e| Error::Config(e.to_string()))?;
        Self::load(&shipped)
    }

    /// Read and check the shipped file; a missing or broken one is
    /// refused with its path.
    pub fn load(shipped: &ShippedLibrary) -> Result<Self> {
        let path = shipped.shelf(Shelf::Assist).join(SETTINGS_FILE);
        let bad = |why: &dyn std::fmt::Display| Error::Config(format!("{}: {why}", path.display()));
        let bytes = shipped
            .read(Shelf::Assist, SETTINGS_FILE, MAX_FILE_BYTES)
            .map_err(|e| bad(&e))?;
        let file: ShippedFile = serde_json::from_slice(&bytes).map_err(|e| bad(&e))?;
        if file.format != SETTINGS_FORMAT {
            return Err(bad(&format!(
                "format {} is not supported (this version reads format {SETTINGS_FORMAT})",
                file.format
            )));
        }
        file.limits_start.check().map_err(|e| bad(&e))?;
        file.network.check().map_err(|e| bad(&e))?;
        if file.endpoint_presets.len() > MAX_CONNECTIONS
            || file.agent_presets.len() > MAX_CONNECTIONS
        {
            return Err(bad(&format!(
                "at most {MAX_CONNECTIONS} presets of each kind"
            )));
        }
        for preset in &file.endpoint_presets {
            let mut e = preset.endpoint.clone();
            if e.model.trim().is_empty() {
                // Checked with a stand-in for the default model it takes.
                e.model = "default".into();
            }
            e.check()
                .map_err(|why| bad(&format!("preset {}: {why}", preset.title)))?;
            if e.timeout_minutes.is_none() {
                let why = format!("preset {}: its timeout_minutes is missing", preset.title);
                return Err(bad(&why));
            }
        }
        for preset in &file.agent_presets {
            preset
                .agent
                .check()
                .map_err(|why| bad(&format!("preset {}: {why}", preset.title)))?;
        }
        Ok(Self {
            permissions: file.permissions,
            limits_start: file.limits_start,
            network: file.network,
            endpoint_presets: file.endpoint_presets,
            agent_presets: file.agent_presets,
        })
    }
}

impl Shipped {
    /// How long a model may send nothing when its connection does not say:
    /// as the preset of its provider on this computer (`local`) or not.
    pub fn reply_wait(&self, provider: Wire, local: bool) -> Wait {
        let endpoints = || self.endpoint_presets.iter().map(|p| &p.endpoint);
        let here = |e: &&EndpointSetting| e.endpoint().is_ok_and(|u| u.is_loopback() == local);
        endpoints()
            .filter(here)
            .find(|e| e.provider == provider)
            .or_else(|| endpoints().find(here))
            .and_then(|e| e.timeout_minutes)
            .unwrap_or(Wait::NO_LIMIT)
    }

    /// [`Self::reply_wait`], as a request takes it.
    pub fn reply_silence(&self, provider: Wire, local: bool) -> Silence {
        reply_silence(self.reply_wait(provider, local))
    }
}

/// Where a run profile comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileSource {
    BuiltIn,
    User,
}

/// One run profile as Settings › AI lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileEntry {
    pub name: String,
    pub source: ProfileSource,
    /// The user's file, for a user profile.
    pub path: Option<PathBuf>,
    /// The profile, or why it is never used.
    pub profile: std::result::Result<RunProfile, String>,
}

/// The user's profiles in `folder` (each read and checked, a broken one
/// with its reason), then the built-in ones; a user file of a built-in's
/// name takes its place, as a run selects it.
pub fn profiles(shipped: &AssistLibrary, folder: Option<&Path>) -> Vec<ProfileEntry> {
    let mut out = Vec::new();
    if let Some(folder) = folder
        && let Ok(entries) = std::fs::read_dir(folder)
    {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        paths.truncate(MAX_CONNECTIONS * 2);
        for path in paths {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(ProfileEntry {
                name,
                source: ProfileSource::User,
                profile: crate::profile::read_file(&path).map_err(|e| e.to_string()),
                path: Some(path),
            });
        }
    }
    for name in shipped.built_in_names() {
        if out.iter().any(|p| p.name == name) {
            continue;
        }
        if let Some(profile) = shipped.built_in(name) {
            out.push(ProfileEntry {
                name: name.to_owned(),
                source: ProfileSource::BuiltIn,
                path: None,
                profile: Ok(profile.clone()),
            });
        }
    }
    out
}

/// Check `text` as the user's profile `name` and replace its file in
/// `folder`. A text that fails the check is refused and the file is
/// left as it was.
pub fn save_profile(folder: &Path, name: &str, text: &str) -> Result<RunProfile> {
    let path = profile_file(folder, name)?;
    let origin = path.display().to_string();
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::Config(format!(
            "run profile {origin}: larger than {MAX_FILE_BYTES} bytes"
        )));
    }
    let profile = RunProfile::parse(text, &origin)?;
    if profile.name != name {
        return Err(Error::Config(format!(
            "run profile {origin}: its name is {:?}; keep {name:?}, the file's name",
            profile.name
        )));
    }
    std::fs::create_dir_all(folder)?;
    sparksmith_io::persistence::atomic_write(&path, text.as_bytes())
        .map_err(|e| Error::Config(format!("{origin}: {e}")))?;
    Ok(profile)
}

/// Remove the user's profile `name` from `folder`; a built-in of that name
/// is used again.
pub fn remove_profile(folder: &Path, name: &str) -> Result<()> {
    let path = profile_file(folder, name)?;
    std::fs::remove_file(&path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))
}

/// The file of the user's profile `name` in `folder`. A name is a file
/// name there, never a path: one that is not a profile name (a `/`, an
/// absolute path, a capital) is refused before anything is touched.
fn profile_file(folder: &Path, name: &str) -> Result<PathBuf> {
    if !crate::profile::valid_name(name) {
        return Err(Error::Config(format!(
            "{name:?} is not a profile name: use a–z, 0–9, '.', '_' and '-'"
        )));
    }
    Ok(folder.join(format!("{name}.json")))
}

#[cfg(test)]
mod tests;
