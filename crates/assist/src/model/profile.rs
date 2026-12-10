//! What the user configures: a connection (endpoint, key), a model with its
//! declared capabilities, and a run's budget. Nothing here is detected, and
//! no behaviour above the backends depends on a vendor's name.
use super::wire::AuthStyle;
use super::{Endpoint, KeySource};
use crate::http::Silence;
use crate::{Error, Result};
use std::time::Duration;

/// Endpoint of the Messages API.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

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

/// A model as configured.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelProfile {
    /// Explicit harness override from this model connection.
    pub harness_profile: Option<String>,
    pub provider: Provider,
    pub model: String,
    pub capabilities: Capabilities,
    pub output: OutputLimits,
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
}
