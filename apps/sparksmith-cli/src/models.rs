//! The model options the headless workflow commands share (`design-body`,
//! `plugin-bench`): a configured model, Anthropic Messages or any
//! OpenAI-compatible endpoint, hosted or on this computer, `--record` and
//! `--replay`; the console a headless run reports to; and `llm-key` and
//! `llm-profile`.
//!
//! The model's capabilities are what the flags declare; nothing is detected.
//! A key comes from a named environment variable or the system keychain, is
//! never printed or written, and is refused over plain HTTP to another
//! computer. `llm-key` stores one in the keychain for one endpoint.
use super::Result;
use sparksmith_assist::escalation::EscalationPolicy;
use sparksmith_assist::http::Silence;
use sparksmith_assist::kv_cache::preflight_kv_cache;
use sparksmith_assist::model::profile::ANTHROPIC_BASE_URL;
use sparksmith_assist::model::{
    self, Budget, Connection, Endpoint, KeySource, ModelBackend, ModelProfile, OutputLimits,
    Provider, Secret, ThinkingBudget, keys,
};
use sparksmith_assist::profile as run_profile;
use sparksmith_assist::settings as ai;
use sparksmith_assist::workflow::control::{ControlAnswer, ControlCard};
use sparksmith_assist::workflow::event::WorkflowEvent;
use sparksmith_assist::workflow::runner::Person;
use sparksmith_assist::workflow::{self, Loaded};
use sparksmith_assist::{AssistLibrary, CallState, Event, RunConfig};
use sparksmith_core::product::SHORT_NAME as CLI;
use std::io::Read as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const USAGE: &str = "model flags (design-body, plugin-bench):
              [--provider anthropic|openai|sparksmith] [--base-url URL] [--model ID] [--key none|keychain|env:NAME]
              [--context-tokens N] [--max-output-tokens N] [--sovereign-max-output-tokens N]
              [--max-reasoning-tokens N] [--frontier-after-phase-turns PHASE=N[,...]]
              [--vision yes|no] [--tools yes|no] [--effort off|low|medium|high]
              [--reasoning-control none|effort|template-flag|anthropic] [--request-timeout SECONDS|none]
              [--max-requests N] [--max-tokens N] [--max-seconds N]
              [--profile NAME] [--record FILE.jsonl | --replay FILE.jsonl]
  llm-preflight [model flags] [--strict]
                                   run a two-probe KV-cache prefix-hit diagnostic against any endpoint
  llm-key set|delete|status --base-url URL
                                   keep a model API key (read from stdin) in the system keychain,
                                   for that endpoint only
  llm-profile list | copy NAME     list run profiles, or copy a shipped one to the config folder to edit";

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

fn yes_no(flag: &str, value: &str) -> Result<bool> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(format!("{flag} is yes or no").into()),
    }
}

fn count<T: std::str::FromStr>(flag: &str, value: &str) -> Result<T> {
    value
        .parse::<T>()
        .map_err(|_| format!("{flag} takes a whole number").into())
}

fn key_source(text: &str) -> Result<KeySource> {
    match text {
        "none" => Ok(KeySource::None),
        "keychain" => Ok(KeySource::Keychain),
        other => match other.strip_prefix("env:") {
            Some(name) if !name.is_empty() => Ok(KeySource::Env(name.to_owned())),
            _ => Err("--key is none, keychain or env:NAME".into()),
        },
    }
}

/// The profile and connection the flags declare.
fn configure(flags: Flags, shipped: &AssistLibrary) -> Result<(RunConfig, Connection)> {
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
                .unwrap_or_else(|| sparksmith_assist::model::account::relay_base_url(""));
            let mut profile = ModelProfile::sparksmith_account(&model);
            if let Some(context) = flags.context {
                profile.capabilities.context_tokens = context;
            }
            let key = KeySource::SparksmithAccount {
                registry_url: sparksmith_io::settings::DEFAULT_REGISTRY_URL.to_owned(),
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
    use sparksmith_assist::model::reasoning::{Reasoning, ReasoningControl};
    // `--effort` is the level a request gets when the harness names none;
    // "none" and "minimal" are off, in that server's word.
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
        // An OpenAI-compatible server given a level takes it as
        // `reasoning_effort`, as before.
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
    let connection = Connection { endpoint, key };
    Ok((config, connection))
}

/// The model's flags (provider, key, capabilities, limits, profile) and
/// `--record`/`--replay`, which the headless commands share.
#[derive(Default)]
pub(super) struct ModelFlags {
    flags: Flags,
    budget: Budget,
    pub(super) record: Option<PathBuf>,
    pub(super) replay: Option<PathBuf>,
}

impl ModelFlags {
    /// Take `flag` with its `value` when it is a model flag; `false` when
    /// it is another command's.
    pub(super) fn take(&mut self, f: &str, value: String) -> Result<bool> {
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

    /// The run's configuration and connection, the shipped defaults filled
    /// in.
    pub(super) fn configure(self) -> Result<(RunConfig, Connection)> {
        if self.record.is_some() && self.replay.is_some() {
            return Err("--record and --replay exclude each other".into());
        }
        let shipped = AssistLibrary::locate()?;
        let (mut config, connection) = configure(self.flags, &shipped)?;
        config.budget = self.budget;
        Ok((config, connection))
    }
}

pub(super) fn print_event(event: Event) {
    match event {
        Event::Request { n, prompt_tokens } => {
            eprintln!("request {n}: ~{prompt_tokens} prompt tokens");
        }
        Event::Response {
            n,
            stop_reason,
            output_tokens,
            seconds,
        } => {
            eprintln!(
                "response {n}: {stop_reason}; {output_tokens} output tokens in {seconds:.0} s"
            );
        }
        Event::Call {
            name,
            state: CallState::Done { step, .. },
            ..
        } => eprintln!(
            "  {name}: ok{}",
            step.map(|s| format!(" — {s}")).unwrap_or_default()
        ),
        Event::Call {
            name,
            state: CallState::Refused { reply },
            ..
        } => eprintln!("  {name}: refused: {}", refusal_line(&reply)),
        Event::Call {
            name,
            state: CallState::NotRun { why },
            ..
        } => eprintln!("  {name}: not run ({why})"),
        // Lines, not pieces as they arrive.
        Event::TextDelta(_)
        | Event::ReasoningDelta(_)
        | Event::Condensed(_)
        | Event::Nudged { .. }
        | Event::RelayTelemetry(_)
        | Event::SubagentGroupStarted { .. }
        | Event::SubagentTaskUpdated { .. }
        | Event::SubagentGroupFinished { .. }
        | Event::Usage(_)
        | Event::Call {
            state: CallState::Writing | CallState::Running { .. },
            ..
        } => {}
        Event::Text(text) => {
            let line: String = text.chars().take(200).collect();
            eprintln!("  model: {line}");
        }
        Event::Warning(text) => eprintln!("warning: {text}"),
    }
}

/// Most characters of a refusal shown on its line.
const REFUSAL_CHARS: usize = 300;

/// Why a call was refused, as one line: what the model read, cut to its
/// first [`REFUSAL_CHARS`] characters, so a headless run's log says what
/// the model was told.
fn refusal_line(reply: &str) -> String {
    let mut line: String = reply.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(REFUSAL_CHARS) {
        line.truncate(end);
        line.push('…');
    }
    line
}

/// The person of a headless run: the run's steps and cards as lines on
/// standard error, each finished step with its seconds; the pinout import
/// is applied (the drafts wait for review in the new project, and nothing
/// is published); a choice the model made stands.
#[derive(Default)]
pub(super) struct Console {
    /// When the current step (or its retry) began.
    step_started: Option<Instant>,
    /// Seconds spent waiting for model replies, summed over the run.
    model_seconds: f64,
}

impl Console {
    /// Seconds since the current step began, restarting the clock.
    fn lap(&mut self) -> f64 {
        let now = Instant::now();
        self.step_started
            .replace(now)
            .map_or(0.0, |started| (now - started).as_secs_f64())
    }
}

impl Person for Console {
    fn event(&mut self, event: &WorkflowEvent) {
        match event {
            WorkflowEvent::Started { label, .. } => eprintln!("{label}"),
            WorkflowEvent::Step {
                step, done, total, ..
            } => {
                self.step_started = Some(Instant::now());
                eprintln!("step {}/{total}: {step}", done + 1);
            }
            WorkflowEvent::StepDone { summary, .. } => {
                let seconds = self.lap();
                if summary.is_empty() {
                    eprintln!("  ({seconds:.1} s)");
                } else {
                    eprintln!("  {summary} ({seconds:.1} s)");
                }
            }
            WorkflowEvent::Retry {
                step,
                attempt,
                of,
                why,
                ..
            } => {
                let seconds = self.lap();
                let why: String = why.chars().take(200).collect();
                eprintln!("  back to {step} ({attempt} of {of}) after {seconds:.1} s: {why}");
            }
            WorkflowEvent::Card {
                card: ControlCard::Choice { field, value, .. },
                ..
            } => eprintln!("  {}: {}", field.title, value.join(", ")),
            WorkflowEvent::Ended { end, .. } => eprintln!("{end:?}"),
            _ => {}
        }
    }

    fn model_event(&mut self, event: &Event) {
        if let Event::Response { seconds, .. } = event {
            self.model_seconds += seconds;
        }
        print_event(event.clone());
    }

    fn answer(&mut self, _step: &str, cards: &[ControlCard]) -> Option<ControlAnswer> {
        cards
            .iter()
            .any(|card| matches!(card, ControlCard::Impact { .. }))
            .then(|| ControlAnswer::Apply {
                leave_out: Vec::new(),
            })
    }
}

/// How long a key read may take before the run says what it waits for.
const KEY_PATIENCE: Duration = Duration::from_secs(2);

/// `work` on its own thread; when it takes longer than `patience`, `say`
/// gets `notice` once while the wait goes on. The result and its seconds.
fn waited<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    patience: Duration,
    notice: &str,
    say: &mut dyn FnMut(&str),
) -> Result<(T, f64)> {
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

/// The connection's backend, its key read first. A keychain read can wait
/// on the system: macOS asks before a program the key was not stored by
/// (a new build too) may read it, and nothing moves until that dialog is
/// answered. So a slow read says what it waits for, and a keychain read
/// prints its seconds.
pub(super) fn connect(
    config: &RunConfig,
    connection: &Connection,
) -> Result<(Box<dyn ModelBackend>, f64)> {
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
pub(super) fn installed_workflow(id: &str) -> Result<Loaded> {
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

/// The user's run-profile folder, when the user directories are known.
fn user_profiles() -> Option<PathBuf> {
    sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| run_profile::user_folder(&dirs.config))
}

/// `llm-preflight [model flags] [--strict]`: two-probe KV-cache hit-rate check.
pub fn preflight(args: &[String]) -> Result<()> {
    let mut flags = ModelFlags::default();
    let mut strict = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--strict" {
            strict = true;
            continue;
        }
        let value = iter
            .next()
            .ok_or_else(|| format!("{arg} needs a value\nusage: {CLI} {USAGE}"))?
            .clone();
        if !flags.take(arg, value)? {
            return Err(format!("unknown option {arg}\nusage: {CLI} {USAGE}").into());
        }
    }
    let (config, connection) = flags.configure()?;
    let (mut backend, _) = connect(&config, &connection)?;
    let report = preflight_kv_cache(backend.as_mut())?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if let Some(ref warning) = report.warning {
        eprintln!("{warning}");
    }
    if strict && !report.verdict.is_healthy() {
        return Err(format!("kv-cache preflight failed: {}", report.verdict.label()).into());
    }
    Ok(())
}

/// `llm-profile list | copy NAME`.
pub fn profile(args: &[String]) -> Result<()> {
    let folder = user_profiles().ok_or("no config folder: set SPARKSMITH_CONFIG_DIR or HOME")?;
    let shipped = AssistLibrary::locate()?;
    match args {
        [action] if action == "list" => {
            for name in shipped.built_in_names() {
                let p = shipped.built_in(name).ok_or("listed")?;
                println!("{name} (shipped) {}", p.models.join(", "));
            }
            if let Ok(entries) = std::fs::read_dir(&folder) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    match run_profile::read_file(&path) {
                        Ok(p) => {
                            println!("{} ({}) {}", p.name, path.display(), p.models.join(", "))
                        }
                        Err(e) => println!("broken: {e}"),
                    }
                }
            }
        }
        [action, name] if action == "copy" => {
            let path = shipped.copy_to_user(name, &folder)?;
            eprintln!(
                "copied to {}; edit it, and it takes the shipped one's place",
                path.display()
            );
        }
        _ => return Err(format!("usage: {CLI} {USAGE}").into()),
    }
    Ok(())
}

/// `llm-key set|delete|status --base-url URL`.
pub fn key(args: &[String]) -> Result<()> {
    let [action, flag, url] = args else {
        return Err(format!("usage: {CLI} {USAGE}").into());
    };
    if flag != "--base-url" {
        return Err(format!("usage: {CLI} {USAGE}").into());
    }
    let endpoint = Endpoint::parse(url)?;
    match action.as_str() {
        "set" => {
            let mut text = String::new();
            std::io::stdin().take(16 * 1024).read_to_string(&mut text)?;
            let secret = Secret::new(&text).ok_or("give the key on standard input")?;
            keys::keychain_store(&endpoint, &secret)?;
            eprintln!("key stored in the system keychain for {}", endpoint.base());
        }
        "delete" => {
            let removed = keys::keychain_delete(&endpoint)?;
            eprintln!(
                "{} {}",
                if removed {
                    "key removed for"
                } else {
                    "no key for"
                },
                endpoint.base()
            );
        }
        "status" => {
            let has = keys::keychain_has(&endpoint);
            eprintln!(
                "{}: {} ({})",
                endpoint.base(),
                if has {
                    "a key is stored"
                } else {
                    "no key stored"
                },
                endpoint.location()
            );
        }
        _ => return Err(format!("usage: {CLI} {USAGE}").into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The configuration and connection the model flags in `text` give.
    fn parse(text: &str) -> Result<(RunConfig, Connection)> {
        let mut flags = ModelFlags::default();
        let mut words = text.split_whitespace().map(str::to_owned);
        while let Some(flag) = words.next() {
            let value = words.next().ok_or(format!("{flag} needs a value"))?;
            if !flags.take(&flag, value)? {
                return Err(format!("unknown option {flag}").into());
            }
        }
        flags.configure()
    }

    #[test]
    fn a_local_model_is_configured_from_its_flags() -> Result<()> {
        let (config, connection) = parse(
            "--provider openai --base-url http://localhost:11434/v1 --model qwen \
             --context-tokens 65536 --vision yes --max-seconds 3600",
        )?;
        let p = &config.profile;
        assert_eq!(p.provider, Provider::OpenAiCompatible);
        assert_eq!(p.model, "qwen");
        assert!(p.capabilities.vision);
        assert_eq!(p.capabilities.context_tokens, 65_536);
        assert_eq!(p.output.per_request, 32_000);
        assert_eq!(connection.key, KeySource::None);
        assert!(connection.endpoint.is_loopback());
        // Only what a flag sets is limited.
        assert_eq!(
            config.budget,
            Budget {
                max_duration: Some(Duration::from_secs(3600)),
                ..Budget::default()
            }
        );
        Ok(())
    }

    #[test]
    fn the_defaults_are_todays_anthropic_run() -> Result<()> {
        let (config, connection) = parse("")?;
        let defaults = RunConfig::shipped_default(&AssistLibrary::locate()?)?;
        // The waits are the shipped settings': 30 minutes for a hosted model.
        let profile = ModelProfile {
            silence: config.profile.silence,
            count_silence: config.profile.count_silence,
            ..defaults.profile.clone()
        };
        assert_eq!(config.profile, profile);
        assert_eq!(profile.silence.after, Some(Duration::from_secs(30 * 60)));
        let (none, _) = parse("--request-timeout none")?;
        assert_eq!(none.profile.silence.after, None);
        assert_eq!(config.run_profile, defaults.run_profile);
        assert_eq!(config.base_prompt, defaults.base_prompt);
        assert_eq!(config.budget, Budget::default());
        // The run reaches what the shipped datasheet profile lets it: no
        // files, so it names no folder; the CLI writes the outputs itself.
        assert_eq!(config.reach, defaults.reach);
        assert!(config.reach.grant().folders.is_empty());
        assert_eq!(connection.key, KeySource::Env("ANTHROPIC_API_KEY".into()));
        Ok(())
    }

    /// A key read the system holds up (the macOS keychain's access dialog)
    /// says what it waits for once, and its seconds count; a quick one says
    /// nothing.
    #[test]
    fn a_slow_key_read_says_what_it_waits_for() -> Result<()> {
        let mut said = Vec::new();
        let (value, seconds) = waited(
            || {
                std::thread::sleep(Duration::from_millis(300));
                7
            },
            Duration::from_millis(20),
            "waiting",
            &mut |line| said.push(line.to_owned()),
        )?;
        assert_eq!((value, said), (7, vec!["waiting".to_owned()]));
        assert!(seconds >= 0.3, "{seconds}");
        let mut said = Vec::new();
        let (value, _) = waited(|| 8, Duration::from_secs(5), "waiting", &mut |line| {
            said.push(line.to_owned())
        })?;
        assert_eq!(value, 8);
        assert!(said.is_empty());
        Ok(())
    }

    /// A refused call's line says why, on one line and bounded.
    #[test]
    fn a_refusal_is_shown_as_one_bounded_line() {
        assert_eq!(
            refusal_line("{\"code\":\"not_found\",\n  \"message\":\"nothing at draft:5\"}"),
            "{\"code\":\"not_found\", \"message\":\"nothing at draft:5\"}"
        );
        let long = refusal_line(&"é".repeat(REFUSAL_CHARS + 10));
        assert_eq!(long.chars().count(), REFUSAL_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn missing_declarations_and_bad_values_are_refused() {
        for bad in [
            "--provider openai --model m --context-tokens 1000",
            "--provider openai --base-url http://localhost:1/v1 --context-tokens 1000",
            "--provider openai --base-url http://localhost:1/v1 --model m",
            "--provider other",
            "--vision maybe",
            "--key secret",
            "--effort extreme",
            "--provider openai --base-url ftp://x --model m --context-tokens 1",
            "--frontier-after-phase-turns schematic=0",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sovereign_budget_and_phase_escalation_flags_configure_run_config() -> Result<()> {
        let (config, _) = parse(
            "--provider openai --base-url http://localhost:11434/v1 --model local-m \
             --context-tokens 65536 --sovereign-max-output-tokens 4096 \
             --max-reasoning-tokens 1024 \
             --frontier-after-phase-turns schematic_and_erc=25,placement=20,routing=35",
        )?;
        assert_eq!(
            config.profile.thinking_budget.sovereign_max_output_tokens,
            Some(4096)
        );
        assert_eq!(
            config.profile.thinking_budget.max_reasoning_tokens,
            Some(1024)
        );
        let esc = config
            .escalation
            .as_ref()
            .ok_or("expected escalation policy")?;
        assert_eq!(esc.threshold_for_phase("schematic_and_erc"), Some(25));
        assert_eq!(esc.threshold_for_phase("placement"), Some(20));
        assert_eq!(esc.threshold_for_phase("routing"), Some(35));
        Ok(())
    }
}
