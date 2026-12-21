//! Shared CLI model-configuration flags, backend connection, and installed
//! workflow lookup used by both `sparksmith` (`design-body`, `llm-preflight`)
//! and developer tools (`sparksmith-plugin-bench`).
use crate::escalation::EscalationPolicy;
use crate::http::Silence;
use crate::model::profile::ANTHROPIC_BASE_URL;
use crate::model::reasoning::{Reasoning, ReasoningControl};
use crate::model::{
    self, Budget, Connection, Endpoint, KeySource, ModelBackend, ModelProfile, OutputLimits,
    Provider, ThinkingBudget,
};
use crate::profile as run_profile;
use crate::settings as ai;
use crate::workflow::{self, Loaded};
use crate::{AssistLibrary, RunConfig};
use std::path::PathBuf;
use std::time::{Duration, Instant};

type DynResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The flags as given, before the profile is built from them.
#[derive(Default)]
struct Flags {
    provider: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    key: Option<String>,
    context: Option<u64>,
    max_output: Option<u32>,
    sovereign_max_output: Option<u32>,
    max_reasoning: Option<u32>,
    frontier_after_phase_turns: Option<String>,
    vision: Option<bool>,
    tools: Option<bool>,
    effort: Option<String>,
    reasoning_control: Option<String>,
    /// How long the model may send nothing.
    request_timeout: Option<Option<Duration>>,
    profile: Option<String>,
}

fn yes_no(flag: &str, value: &str) -> DynResult<bool> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(format!("{flag} is yes or no").into()),
    }
}

fn count<T: std::str::FromStr>(flag: &str, value: &str) -> DynResult<T> {
    value
        .parse::<T>()
        .map_err(|_| format!("{flag} takes a whole number").into())
}

fn key_source(text: &str) -> DynResult<KeySource> {
    match text {
        "none" => Ok(KeySource::None),
        "keychain" => Ok(KeySource::Keychain),
        other => match other.strip_prefix("env:") {
            Some(name) if !name.is_empty() => Ok(KeySource::Env(name.to_owned())),
            _ => Err("--key is none, keychain or env:NAME".into()),
        },
    }
}

/// The user's run-profile folder, when the user directories are known.
pub fn user_profiles() -> Option<PathBuf> {
    sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| run_profile::user_folder(&dirs.config))
}

/// The profile and connection the flags declare.
fn configure(flags: Flags, shipped: &AssistLibrary) -> DynResult<(RunConfig, Connection)> {
    let provider = Provider::parse(flags.provider.as_deref().unwrap_or("anthropic"))?;
    let (mut profile, base, key) = match provider {
        Provider::Anthropic => {
            let model = flags.model.unwrap_or_else(|| shipped.default_model.clone());
            let base = flags.base_url.unwrap_or_else(|| {
                std::env::var("ANTHROPIC_BASE_URL")
                    .ok()
                    .filter(|b| b.starts_with("https://"))
                    .unwrap_or_else(|| ANTHROPIC_BASE_URL.into())
            });
            let mut profile = ModelProfile::anthropic(&model);
            if let Some(context) = flags.context {
                profile.capabilities.context_tokens = context;
            }
            let key = KeySource::Env("ANTHROPIC_API_KEY".into());
            (profile, base, key)
        }
        Provider::OpenAiCompatible => {
            let base = flags.base_url.ok_or(
                "--provider openai needs --base-url (for example http://localhost:11434/v1)",
            )?;
            let model = flags.model.ok_or("--provider openai needs --model")?;
            let context = flags.context.ok_or(
                "--provider openai needs --context-tokens: the context the server gives this model",
            )?;
            let profile = ModelProfile::openai_compatible(&model, context);
            (profile, base, KeySource::None)
        }
        Provider::SparksmithAccount => {
            let model = flags.model.unwrap_or_default();
            let base = flags
                .base_url
                .unwrap_or_else(|| crate::model::account::relay_base_url(""));
            let mut profile = ModelProfile::sparksmith_account(&model);
            if let Some(context) = flags.context {
                profile.capabilities.context_tokens = context;
            }
            let key = KeySource::SparksmithAccount {
                registry_url: sparksmith_io::settings::effective_registry_url(
                    sparksmith_io::settings::DEFAULT_REGISTRY_URL,
                ),
            };
            (profile, base, key)
        }
    };
    if let Some(n) = flags.max_output {
        let after = OutputLimits::for_context(profile.capabilities.context_tokens).after_cut;
        profile.output = OutputLimits {
            per_request: n,
            after_cut: after.max(n),
        };
    }
    let env_tb = ThinkingBudget::from_env()?;
    let cli_tb = ThinkingBudget {
        sovereign_max_output_tokens: flags.sovereign_max_output,
        max_reasoning_tokens: flags.max_reasoning,
    };
    profile.thinking_budget = profile
        .thinking_budget
        .merge_with(env_tb)
        .merge_with(cli_tb);
    if let Some(v) = flags.vision {
        profile.capabilities.vision = v;
    }
    if let Some(v) = flags.tools {
        profile.capabilities.tool_calling = v;
    }
    let (level, off_word) = match flags.effort.as_deref() {
        None => (None, "none"),
        Some(word @ ("none" | "minimal")) => (Some(Reasoning::Off), word),
        Some(word) => match Reasoning::parse(word) {
            Some(level) => (Some(level), "none"),
            None => {
                return Err("--effort is one of off, none, minimal, low, medium, high".into());
            }
        },
    };
    let control = match flags.reasoning_control.as_deref() {
        Some("none") => Some(ReasoningControl::None),
        Some("effort") => Some(ReasoningControl::Effort {
            off_word: off_word.into(),
        }),
        Some("template-flag") => Some(ReasoningControl::TemplateFlag {
            budget_field: None,
            budgets: Default::default(),
        }),
        Some("anthropic") => Some(ReasoningControl::Anthropic),
        Some(_) => {
            return Err(
                "--reasoning-control is one of none, effort, template-flag, anthropic".into(),
            );
        }
        None if level.is_some() && provider == Provider::OpenAiCompatible => {
            Some(ReasoningControl::Effort {
                off_word: off_word.into(),
            })
        }
        None => None,
    };
    if let Some(control) = control {
        profile.reasoning.control = control;
    }
    if level.is_some() {
        profile.reasoning.default = level;
    }
    let endpoint = Endpoint::parse(&base)?;
    let settings = ai::Shipped::locate()?;
    let wire = match provider {
        Provider::Anthropic => ai::Wire::Anthropic,
        Provider::OpenAiCompatible => ai::Wire::Openai,
        Provider::SparksmithAccount => ai::Wire::SparksmithAccount,
    };
    profile.silence = Silence {
        after: flags
            .request_timeout
            .unwrap_or_else(|| settings.reply_silence(wire, endpoint.is_loopback()).after),
        set_in: "--request-timeout",
    };
    let dirs = sparksmith_io::settings::UserDirs::from_env().ok();
    let network = ai::network(dirs.as_ref().map(|d| d.config.as_path()))?;
    profile.count_silence = ai::Network::silence(network.count);
    let mut config = RunConfig::new(
        shipped,
        profile,
        flags.profile.as_deref(),
        user_profiles().as_deref(),
    )?;
    let mut escalation = EscalationPolicy::from_env()?;
    if let Some(spec) = flags.frontier_after_phase_turns.as_deref() {
        let parsed = EscalationPolicy::parse_phase_turns_spec(spec)?;
        let mut pol = escalation.unwrap_or_else(EscalationPolicy::hybrid_default);
        for (phase, limit) in parsed {
            pol.frontier_after_phase_turns.insert(phase, limit);
        }
        pol.check()
            .map_err(|why| format!("--frontier-after-phase-turns: {why}"))?;
        escalation = Some(pol);
    }
    config.escalation = escalation;
    let key = match flags.key {
        Some(text) => key_source(&text)?,
        None => key,
    };
    if let KeySource::SparksmithAccount { registry_url } = &key {
        endpoint.check_sparksmith_account_allowed(registry_url)?;
    }
    let connection = Connection { endpoint, key };
    Ok((config, connection))
}

/// The model's flags (provider, key, capabilities, limits, profile) and
/// `--record`/`--replay`, which the headless commands share.
#[derive(Default)]
pub struct ModelFlags {
    flags: Flags,
    budget: Budget,
    pub record: Option<PathBuf>,
    pub replay: Option<PathBuf>,
}

impl ModelFlags {
    /// Take `flag` with its `value` when it is a model flag; `false` when
    /// it is another command's.
    pub fn take(&mut self, f: &str, value: String) -> DynResult<bool> {
        let (flags, budget) = (&mut self.flags, &mut self.budget);
        match f {
            "--provider" => flags.provider = Some(value),
            "--base-url" => flags.base_url = Some(value),
            "--model" => flags.model = Some(value),
            "--key" => flags.key = Some(value),
            "--context-tokens" => flags.context = Some(count(f, &value)?),
            "--max-output-tokens" => flags.max_output = Some(count(f, &value)?),
            "--sovereign-max-output-tokens" => flags.sovereign_max_output = Some(count(f, &value)?),
            "--max-reasoning-tokens" => flags.max_reasoning = Some(count(f, &value)?),
            "--frontier-after-phase-turns" => flags.frontier_after_phase_turns = Some(value),
            "--vision" => flags.vision = Some(yes_no(f, &value)?),
            "--tools" => flags.tools = Some(yes_no(f, &value)?),
            "--effort" => flags.effort = Some(value),
            "--reasoning-control" => flags.reasoning_control = Some(value),
            "--request-timeout" => {
                flags.request_timeout = Some(match value.as_str() {
                    "none" => None,
                    "0" => return Err(format!("{f} is seconds, or none").into()),
                    _ => Some(Duration::from_secs(count(f, &value)?)),
                });
            }
            "--profile" => flags.profile = Some(value),
            "--max-requests" => budget.max_requests = Some(count(f, &value)?),
            "--max-tokens" => budget.max_total_tokens = Some(count(f, &value)?),
            "--max-seconds" => {
                budget.max_duration = Some(Duration::from_secs(count(f, &value)?));
            }
            "--record" => self.record = Some(PathBuf::from(value)),
            "--replay" => self.replay = Some(PathBuf::from(value)),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The run's configuration and connection, the shipped defaults filled in.
    pub fn configure(self) -> DynResult<(RunConfig, Connection)> {
        if self.record.is_some() && self.replay.is_some() {
            return Err("--record and --replay exclude each other".into());
        }
        let shipped = AssistLibrary::locate()?;
        let (mut config, connection) = configure(self.flags, &shipped)?;
        config.budget = self.budget;
        Ok((config, connection))
    }
}

/// How long a key read may take before the run says what it waits for.
const KEY_PATIENCE: Duration = Duration::from_secs(2);

/// `work` on its own thread; when it takes longer than `patience`, `say`
/// gets `notice` once while the wait goes on. The result and its seconds.
pub fn waited<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    patience: Duration,
    notice: &str,
    say: &mut dyn FnMut(&str),
) -> DynResult<(T, f64)> {
    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("key-read".into())
        .spawn(move || {
            let _ = tx.send(work());
        })?;
    let value = match rx.recv_timeout(patience) {
        Ok(value) => value,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            say(notice);
            rx.recv().map_err(|_| "the key could not be read")?
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err("the key could not be read".into());
        }
    };
    Ok((value, started.elapsed().as_secs_f64()))
}

/// The connection's backend, its key read first.
pub fn connect(
    config: &RunConfig,
    connection: &Connection,
) -> DynResult<(Box<dyn ModelBackend>, f64)> {
    let source = connection.key.clone();
    let endpoint = connection.endpoint.clone();
    let keychain = source == KeySource::Keychain;
    let notice = format!(
        "waiting for the system keychain: allow access to the key for {} in the system's dialog \
         (it asks again after each new build; --key env:NAME does not wait)",
        endpoint.base()
    );
    let (key, seconds) = waited(
        move || source.resolve(&endpoint),
        KEY_PATIENCE,
        &notice,
        &mut |line| eprintln!("{line}"),
    )?;
    let key = key?;
    if keychain {
        eprintln!("key: read from the system keychain in {seconds:.1} s");
    }
    let backend = model::connect_with_key(&config.profile, &connection.endpoint, key)?;
    Ok((backend, seconds))
}

/// The workflow `id` as this program lists it.
pub fn installed_workflow(id: &str) -> DynResult<Loaded> {
    let listed = workflow::load::host();
    let found = listed
        .iter()
        .find(|l| l.id == id)
        .ok_or_else(|| format!("the workflow {id} is not installed"))?;
    if !found.why_not.is_empty() {
        return Err(format!("{id} cannot run: {}", found.why_not.join("; ")).into());
    }
    Ok(found
        .loaded
        .clone()
        .ok_or_else(|| format!("{id} did not load"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_refuses_sparksmith_account_token_to_arbitrary_base_url() -> DynResult<()> {
        let shipped = AssistLibrary::locate()?;
        let mut flags = Flags {
            provider: Some("sparksmith".into()),
            base_url: Some("https://attacker.example.com/v1".into()),
            ..Flags::default()
        };
        let err = configure(flags, &shipped)
            .err()
            .ok_or("expected arbitrary --base-url with --provider sparksmith to be refused")?;
        assert!(
            err.to_string()
                .contains("refusing to send the Sparksmith account token"),
            "unexpected error: {err}"
        );

        // Default ai.sparksmith.io and explicit loopback remain permitted.
        flags = Flags {
            provider: Some("sparksmith".into()),
            ..Flags::default()
        };
        let (_, default_conn) = configure(flags, &shipped)?;
        assert_eq!(
            default_conn.endpoint.base(),
            crate::model::account::SPARKSMITH_AI_BASE_URL
        );

        let loopback_flags = Flags {
            provider: Some("sparksmith".into()),
            base_url: Some("http://127.0.0.1:8787/v1".into()),
            ..Flags::default()
        };
        let (_, loopback_conn) = configure(loopback_flags, &shipped)?;
        assert!(loopback_conn.endpoint.is_loopback());
        Ok(())
    }
}
