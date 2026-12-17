//! What the user configures: a connection (endpoint, key), a model with its
//! declared capabilities, and a run's budget. Nothing here is detected, and
//! no behaviour above the backends depends on a vendor's name.
use super::wire::AuthStyle;
use super::{Endpoint, KeySource};
use crate::http::Silence;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Endpoint of the Messages API.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// Sensible default per-request output cap for sovereign / tier-1 models when
/// bounded thinking is enabled (large enough for multi-op tool batches while
/// preventing multi-thousand-token chain-of-thought runaway).
pub const DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS: u32 = 4_096;
/// Default per-request reasoning / thinking token cap for sovereign / open
/// models so `<think>` blocks never consume 73–85% of output tokens.
pub const DEFAULT_SOVEREIGN_MAX_REASONING_TOKENS: u32 = 1_536;
/// Environment variable overriding `ThinkingBudget::sovereign_max_output_tokens`.
pub const SOVEREIGN_MAX_OUTPUT_TOKENS_ENV: &str = "SPARKSMITH_SOVEREIGN_MAX_OUTPUT_TOKENS";
/// Environment variable overriding `ThinkingBudget::max_reasoning_tokens`.
pub const MAX_REASONING_TOKENS_ENV: &str = "SPARKSMITH_MAX_REASONING_TOKENS";

/// Which wire format an endpoint speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    /// Anthropic Messages.
    Anthropic,
    /// OpenAI-compatible chat completions: Ollama, LM Studio, `llama-server`,
    /// OpenAI, OpenRouter or any such URL.
    OpenAiCompatible,
    /// Built-in Sparksmith account relay (OpenAI-compatible with Sparksmith
    /// account bearer authentication and prepaid euro credits).
    SparksmithAccount,
}

impl Provider {
    /// `anthropic`, `openai`, or `sparksmith` (the CLI flag).
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAiCompatible),
            "sparksmith" | "account" => Ok(Self::SparksmithAccount),
            other => Err(Error::Config(format!(
                "provider {other:?}: use anthropic, openai, or sparksmith"
            ))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic Messages",
            Self::OpenAiCompatible => "OpenAI-compatible",
            Self::SparksmithAccount => "Sparksmith account",
        }
    }

    pub(super) fn auth_style(self) -> AuthStyle {
        match self {
            Self::Anthropic => AuthStyle::ApiKeyHeader,
            Self::OpenAiCompatible | Self::SparksmithAccount => AuthStyle::Bearer,
        }
    }
}

/// What a configured model can do, as declared.
#[derive(Clone, Debug, PartialEq)]
pub struct Capabilities {
    pub tool_calling: bool,
    /// It accepts images.
    pub vision: bool,
    /// It takes prompt-cache breakpoints.
    pub caching: bool,
    /// It takes the adaptive thinking parameter.
    pub adaptive_thinking: bool,
    /// It takes the server-side refusal fallback.
    pub server_fallback: bool,
    /// Prompt plus output tokens one request may hold.
    pub context_tokens: u64,
}

/// Output tokens per request. These come from the model's configuration and
/// stay near what it supports, because reasoning counts against them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputLimits {
    pub per_request: u32,
    /// For the request after one that was cut off at its limit.
    pub after_cut: u32,
}

impl OutputLimits {
    /// The defaults for a declared context: half of it, up to 32 000 tokens,
    /// and three quarters of it, up to 64 000, after a cut-off.
    pub fn for_context(context_tokens: u64) -> Self {
        let part = |n: u64, d: u64, top: u32| {
            u32::try_from(context_tokens.saturating_mul(n) / d)
                .unwrap_or(top)
                .min(top)
        };
        Self {
            per_request: part(1, 2, 32_000),
            after_cut: part(3, 4, 64_000),
        }
    }
}

/// Generic per-request output and thinking/reasoning token caps for sovereign
/// or tier-1 endpoints. Prevents uncapped chain-of-thought runaway on
/// reasoning-capable local/OpenAI-compatible models without hardcoding any
/// host or model name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThinkingBudget {
    /// Hard per-request output token ceiling applied on sovereign / tier-1
    /// requests (`max_tokens` / `max_completion_tokens` on direct endpoints,
    /// `X-Sparksmith-Sovereign-Max-Output-Tokens` on `SparksmithAccount`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sovereign_max_output_tokens: Option<u32>,
    /// Maximum reasoning / thinking tokens per request (`chat_template_kwargs`
    /// budget field for `TemplateFlag` servers, `thinking.budget_tokens` for
    /// non-adaptive Anthropic, `X-Sparksmith-Max-Reasoning-Tokens` on relays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reasoning_tokens: Option<u32>,
}

impl ThinkingBudget {
    /// Sensible default cap for sovereign / tier-1 models (`4096` output tokens,
    /// `1536` max reasoning tokens to prevent `<think>` token runaway).
    pub const fn sovereign_default() -> Self {
        Self {
            sovereign_max_output_tokens: Some(DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS),
            max_reasoning_tokens: Some(DEFAULT_SOVEREIGN_MAX_REASONING_TOKENS),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sovereign_max_output_tokens.is_none() && self.max_reasoning_tokens.is_none()
    }

    /// Read optional caps from `SPARKSMITH_SOVEREIGN_MAX_OUTPUT_TOKENS` and
    /// `SPARKSMITH_MAX_REASONING_TOKENS`. Empty values are ignored; invalid or
    /// out-of-range values fail loudly.
    pub fn from_env() -> Result<Self> {
        let parse_env = |name: &str| -> Result<Option<u32>> {
            match std::env::var(name) {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Ok(None);
                    }
                    let value = trimmed.parse::<u32>().map_err(|_| {
                        Error::Config(format!("{name}: expected a whole number, got {raw:?}"))
                    })?;
                    Ok(Some(value))
                }
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(std::env::VarError::NotUnicode(_)) => {
                    Err(Error::Config(format!("{name}: must be valid UTF-8")))
                }
            }
        };
        let budget = Self {
            sovereign_max_output_tokens: parse_env(SOVEREIGN_MAX_OUTPUT_TOKENS_ENV)?,
            max_reasoning_tokens: parse_env(MAX_REASONING_TOKENS_ENV)?,
        };
        budget.check().map_err(Error::Config)?;
        Ok(budget)
    }

    /// Validate configured caps against safe bounds.
    pub fn check(&self) -> std::result::Result<(), String> {
        if let Some(cap) = self.sovereign_max_output_tokens
            && !crate::settings::OUTPUT_RANGE.contains(&cap)
        {
            return Err(format!(
                "sovereign_max_output_tokens must be {} to {} tokens (got {cap})",
                crate::settings::OUTPUT_RANGE.start(),
                crate::settings::OUTPUT_RANGE.end(),
            ));
        }
        if let Some(cap) = self.max_reasoning_tokens
            && !(1..=*crate::settings::OUTPUT_RANGE.end()).contains(&cap)
        {
            return Err(format!(
                "max_reasoning_tokens must be 1 to {} tokens (got {cap})",
                crate::settings::OUTPUT_RANGE.end(),
            ));
        }
        Ok(())
    }

    /// Apply `sovereign_max_output_tokens` to `requested` when `apply_sovereign_cap`
    /// is true (e.g. OpenAI-compatible sovereign endpoints or `eu-sovereign` mode).
    pub fn effective_max_output(&self, requested: u32, apply_sovereign_cap: bool) -> u32 {
        if !apply_sovereign_cap {
            return requested;
        }
        match self.sovereign_max_output_tokens {
            Some(cap) if cap > 0 => requested.min(cap),
            _ => requested,
        }
    }

    /// Overlay `other` onto `self`; any `Some` field in `other` takes precedence.
    pub fn merge_with(self, other: Self) -> Self {
        Self {
            sovereign_max_output_tokens: other
                .sovereign_max_output_tokens
                .or(self.sovereign_max_output_tokens),
            max_reasoning_tokens: other.max_reasoning_tokens.or(self.max_reasoning_tokens),
        }
    }
}

/// A model as configured.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelProfile {
    /// Explicit harness override from this model connection.
    pub harness_profile: Option<String>,
    pub provider: Provider,
    pub model: String,
    pub capabilities: Capabilities,
    pub output: OutputLimits,
    /// Optional per-request output & reasoning caps for sovereign / tier-1 models.
    pub thinking_budget: ThinkingBudget,
    /// How this connection sends a request's reasoning level, and the
    /// level a request gets when the harness names none.
    pub reasoning: super::reasoning::ReasoningSetting,
    /// How long the model may send nothing before a request is given up.
    pub silence: Silence,
    /// The same for counting a prompt's tokens.
    pub count_silence: Silence,
}

/// The context of a model on the Messages API.
const ANTHROPIC_CONTEXT: u64 = 1_000_000;

impl ModelProfile {
    /// A model on the Messages API. Its capabilities are the ones that API
    /// declares for its current models. The limits are today's: 32 000 output tokens a request and
    /// 64 000 after a cut-off.
    pub fn anthropic(model: &str) -> Self {
        Self {
            harness_profile: None,
            provider: Provider::Anthropic,
            model: model.to_owned(),
            capabilities: Capabilities {
                tool_calling: true,
                vision: true,
                caching: true,
                adaptive_thinking: true,
                // The run profile that lists the model declares it
                // (`RunProfile::declare`).
                server_fallback: false,
                context_tokens: ANTHROPIC_CONTEXT,
            },
            output: OutputLimits {
                per_request: 32_000,
                after_cut: 64_000,
            },
            thinking_budget: ThinkingBudget::default(),
            reasoning: super::reasoning::ReasoningSetting::anthropic(
                super::reasoning::Reasoning::High,
            ),
            silence: Silence::default(),
            count_silence: Silence::default(),
        }
    }

    /// A model on an OpenAI-compatible endpoint, with what the user declared.
    /// `context_tokens` is what the server gives this model, not what the
    /// weights could take. Tool calling is assumed until declared otherwise;
    /// everything else stays off until declared.
    pub fn openai_compatible(model: &str, context_tokens: u64) -> Self {
        Self {
            harness_profile: None,
            provider: Provider::OpenAiCompatible,
            model: model.to_owned(),
            capabilities: Capabilities {
                tool_calling: true,
                vision: false,
                caching: false,
                adaptive_thinking: false,
                server_fallback: false,
                context_tokens,
            },
            output: OutputLimits::for_context(context_tokens),
            thinking_budget: ThinkingBudget::default(),
            reasoning: super::reasoning::ReasoningSetting::none(),
            silence: Silence::default(),
            count_silence: Silence::default(),
        }
    }

    /// Built-in Sparksmith account relay profile: always routes via `model = "auto"`
    /// so the private relay harness owns model selection per privacy mode
    /// (`eu-sovereign` / `eu-hybrid` / `frontier`), with unconditional vision,
    /// prompt caching, and tool calling enabled.
    pub fn sparksmith_account(_model: &str) -> Self {
        Self {
            harness_profile: None,
            provider: Provider::SparksmithAccount,
            model: super::account::SPARKSMITH_AI_MODEL.to_owned(),
            capabilities: Capabilities {
                tool_calling: true,
                vision: true,
                caching: true,
                adaptive_thinking: false,
                server_fallback: false,
                context_tokens: super::account::SPARKSMITH_AI_CONTEXT,
            },
            output: OutputLimits {
                per_request: 16_384,
                after_cut: 32_768,
            },
            thinking_budget: ThinkingBudget::default(),
            reasoning: super::reasoning::ReasoningSetting {
                control: super::reasoning::ReasoningControl::Effort {
                    off_word: "none".into(),
                },
                default: Some(super::reasoning::Reasoning::Low),
            },
            silence: Silence::default(),
            count_silence: Silence::default(),
        }
    }

    /// Attach a [`ThinkingBudget`] to this profile.
    pub fn with_thinking_budget(mut self, budget: ThinkingBudget) -> Self {
        self.thinking_budget = budget;
        self
    }

    /// Check the configuration before any request.
    pub fn check(&self) -> Result<()> {
        if self.model.trim().is_empty() {
            return Err(Error::Config("give a model name".into()));
        }
        if self.capabilities.context_tokens == 0 {
            return Err(Error::Config(format!(
                "declare the context size of {} (the tokens the server gives it)",
                self.model
            )));
        }
        if self.output.per_request == 0 {
            return Err(Error::Config("the output limit must be above 0".into()));
        }
        self.thinking_budget.check().map_err(Error::Config)?;
        Ok(())
    }

    /// One line for the review report.
    pub fn declared(&self) -> String {
        let c = &self.capabilities;
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        format!(
            "tools {}, vision {}, caching {}, context {} tokens, output {} tokens a request",
            yes_no(c.tool_calling),
            yes_no(c.vision),
            yes_no(c.caching),
            c.context_tokens,
            self.output.per_request,
        )
    }
}

/// An endpoint and where its key comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub endpoint: Endpoint,
    pub key: KeySource,
}

/// What one run may use: request, token and time caps, the same for every
/// model, hosted or local. `None` is no limit, and no limit is the default:
/// only the person sets one (Settings, a `--max-*` flag, a workflow of their
/// own). Sparksmith keeps no prices; billing is the provider's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Budget {
    pub max_requests: Option<u32>,
    /// Output tokens of the whole run.
    pub max_output_tokens: Option<u64>,
    /// Prompt plus output tokens of the whole run, every request counted.
    pub max_total_tokens: Option<u64>,
    pub max_duration: Option<Duration>,
}

impl Budget {
    /// The smaller of both limits, each by each.
    pub fn within(self, other: Self) -> Self {
        Self {
            max_requests: smaller(self.max_requests, other.max_requests),
            max_output_tokens: smaller(self.max_output_tokens, other.max_output_tokens),
            max_total_tokens: smaller(self.max_total_tokens, other.max_total_tokens),
            max_duration: smaller(self.max_duration, other.max_duration),
        }
    }
}

/// The smaller limit; `None` is no limit.
fn smaller<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_limits_scale_with_the_context_and_stay_generous() {
        // A small context: half for the output, three quarters after a cut.
        let small = OutputLimits::for_context(16_384);
        assert_eq!((small.per_request, small.after_cut), (8_192, 12_288));
        let large = OutputLimits::for_context(262_144);
        assert_eq!((large.per_request, large.after_cut), (32_000, 64_000));
        // Far above the 806 tokens a local tool call took with room, and the
        // 800 at which the same call was cut off.
        assert!(OutputLimits::for_context(8_192).per_request > 4 * 800);
    }

    #[test]
    fn capabilities_are_declared_never_inferred_from_a_name() {
        // A Claude id on an OpenAI-compatible proxy gets what was declared.
        let p = ModelProfile::openai_compatible("claude-opus-5-5", 100_000);
        assert!(!p.capabilities.caching);
    }

    #[test]
    fn an_undeclared_context_or_model_is_refused() {
        assert!(ModelProfile::anthropic("claude-opus-5-5").check().is_ok());
        assert!(ModelProfile::anthropic("any-model-id").check().is_ok());
        assert!(ModelProfile::anthropic(" ").check().is_err());
        assert!(ModelProfile::openai_compatible("local", 0).check().is_err());
        assert!(ModelProfile::openai_compatible(" ", 1000).check().is_err());
        assert!(
            ModelProfile::openai_compatible("local", 1000)
                .check()
                .is_ok()
        );
    }

    #[test]
    fn sparksmith_account_always_routes_auto_with_vision() {
        for legacy in ["", "auto", "zai-org/GLM-5.3", "claude-sonnet-4-5"] {
            let p = ModelProfile::sparksmith_account(legacy);
            assert_eq!(p.provider, Provider::SparksmithAccount);
            assert_eq!(p.model, "auto");
            assert!(p.capabilities.vision);
            assert!(p.capabilities.tool_calling);
            assert!(p.capabilities.caching);
            assert!(p.check().is_ok());
        }
    }

    #[test]
    fn thinking_budget_validates_bounds_and_caps_sovereign_output() {
        let def = ThinkingBudget::sovereign_default();
        assert_eq!(
            def.sovereign_max_output_tokens,
            Some(DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS)
        );
        assert_eq!(
            def.max_reasoning_tokens,
            Some(DEFAULT_SOVEREIGN_MAX_REASONING_TOKENS)
        );
        assert!(
            (1_024..=2_048).contains(&DEFAULT_SOVEREIGN_MAX_REASONING_TOKENS),
            "sovereign reasoning cap must sit in 1024..=2048"
        );
        assert_eq!(def.check(), Ok(()));
        assert_eq!(
            def.effective_max_output(32_000, true),
            DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS
        );
        assert_eq!(def.effective_max_output(2_048, true), 2_048);
        assert_eq!(def.effective_max_output(32_000, false), 32_000);

        let too_small = ThinkingBudget {
            sovereign_max_output_tokens: Some(10),
            max_reasoning_tokens: None,
        };
        assert!(too_small.check().is_err());

        let zero_reason = ThinkingBudget {
            sovereign_max_output_tokens: None,
            max_reasoning_tokens: Some(0),
        };
        assert!(zero_reason.check().is_err());

        let merged = def.merge_with(ThinkingBudget {
            sovereign_max_output_tokens: None,
            max_reasoning_tokens: Some(1_024),
        });
        assert_eq!(
            merged.sovereign_max_output_tokens,
            Some(DEFAULT_SOVEREIGN_MAX_OUTPUT_TOKENS)
        );
        assert_eq!(merged.max_reasoning_tokens, Some(1_024));
    }
}
