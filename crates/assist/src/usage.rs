//! Token usage a model reports, in neutral names, and the run's tally of
//! it. The run's caps (requests, output tokens, total tokens, time) are
//! checked against the tally. Optional approximate USD estimates for well-known
//! BYO Anthropic / OpenAI models are computed for display only; Sparksmith
//! account runs never show USD estimates, and unknown/local models return none.
use crate::model::Provider;
use serde::{Deserialize, Serialize};

/// Estimated tokens from UTF-8 bytes when the provider has no count. The
/// chat's scripted workload provides the reference for this estimate.
pub fn estimated_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(3)
}

/// The UTF-8 bytes [`estimated_tokens`] counts as `tokens`.
pub fn estimated_bytes(tokens: u64) -> u64 {
    tokens.saturating_mul(3)
}

/// Estimated output includes thinking text and tool arguments as generated.
pub fn estimated_output_tokens(parts: &[crate::model::Part]) -> u64 {
    use crate::model::Part;
    let bytes = parts
        .iter()
        .map(|part| match part {
            Part::Reasoning { text, .. } | Part::Text { text, .. } => text.len() as u64,
            Part::ToolCall { input, .. } => input.to_string().len() as u64,
            _ => 0,
        })
        .fold(0, u64::saturating_add);
    estimated_tokens(bytes)
}

/// Token counts of one response, in neutral names.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Of `output_tokens`, those the server reports as reasoning; 0 when
    /// it reports none.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl Usage {
    /// The whole prompt: uncached, written and read.
    pub fn prompt(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.cache_read_tokens)
    }

    pub fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }
}

/// Characters of a reply's reasoning, and of its answer: its text and its
/// calls' input as written.
pub fn chars_of(content: &[crate::model::Part]) -> (u64, u64) {
    let mut reasoning = 0u64;
    let mut answer = 0u64;
    for part in content {
        let n = |s: &str| u64::try_from(s.chars().count()).unwrap_or(u64::MAX);
        match part {
            crate::model::Part::Reasoning { text, .. } => {
                reasoning = reasoning.saturating_add(n(text))
            }
            crate::model::Part::Text { text, .. } => answer = answer.saturating_add(n(text)),
            crate::model::Part::ToolCall { input, .. } => {
                answer = answer.saturating_add(n(&input.to_string()));
            }
            _ => {}
        }
    }
    (reasoning, answer)
}

/// Attempted requests and reported tokens so far. The shared request driver
/// counts an attempt before sending; failed attempts may have no token report.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Tally {
    pub usage: Usage,
    pub usage_estimated: bool,
    pub requests: u32,
    /// Characters of the replies' reasoning, and of their answers (text
    /// and calls): the measure where a server reports no reasoning tokens.
    pub reasoning_chars: u64,
    pub answer_chars: u64,
}

/// Tooltip explaining that displayed BYO USD numbers are approximate list-rate estimates.
pub const BYO_USD_ESTIMATE_TOOLTIP: &str = "Approximate USD estimate from public list rates for BYO API keys. Actual billing is set by your provider.";

/// USD per 1 000 000 tokens for each reported token bucket.
#[derive(Clone, Copy, Debug)]
struct RatesPerMillion {
    input: f64,
    cache_write: f64,
    cache_read: f64,
    output: f64,
}

fn matches_family(model: &str, prefix: &str) -> bool {
    model == prefix
        || model
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'))
}

fn anthropic_rates(model: &str) -> Option<RatesPerMillion> {
    let m = model.strip_prefix("anthropic/").unwrap_or(model);
    if matches_family(m, "claude-opus-5")
        || matches_family(m, "claude-opus-4-6")
        || matches_family(m, "claude-opus-4.6")
        || matches_family(m, "claude-opus-4-5")
        || matches_family(m, "claude-opus-4.5")
    {
        Some(RatesPerMillion {
            input: 5.0,
            cache_write: 6.25,
            cache_read: 0.50,
            output: 25.0,
        })
    } else if matches_family(m, "claude-opus-4") || matches_family(m, "claude-3-opus") {
        Some(RatesPerMillion {
            input: 15.0,
            cache_write: 18.75,
            cache_read: 1.50,
            output: 75.0,
        })
    } else if matches_family(m, "claude-sonnet-5")
        || matches_family(m, "claude-sonnet-4")
        || matches_family(m, "claude-3-7-sonnet")
        || matches_family(m, "claude-3-5-sonnet")
        || matches_family(m, "claude-3-sonnet")
    {
        Some(RatesPerMillion {
            input: 3.0,
            cache_write: 3.75,
            cache_read: 0.30,
            output: 15.0,
        })
    } else if matches_family(m, "claude-haiku-5") || matches_family(m, "claude-haiku-4") {
        Some(RatesPerMillion {
            input: 1.0,
            cache_write: 1.25,
            cache_read: 0.10,
            output: 5.0,
        })
    } else if matches_family(m, "claude-3-5-haiku") {
        Some(RatesPerMillion {
            input: 0.80,
            cache_write: 1.00,
            cache_read: 0.08,
            output: 4.0,
        })
    } else if matches_family(m, "claude-3-haiku") {
        Some(RatesPerMillion {
            input: 0.25,
            cache_write: 0.30,
            cache_read: 0.03,
            output: 1.25,
        })
    } else {
        None
    }
}

fn openai_rates(model: &str) -> Option<RatesPerMillion> {
    let m = model.strip_prefix("openai/").unwrap_or(model);
    if matches_family(m, "gpt-5-nano") {
        Some(RatesPerMillion {
            input: 0.05,
            cache_write: 0.05,
            cache_read: 0.005,
            output: 0.40,
        })
    } else if matches_family(m, "gpt-5-mini") {
        Some(RatesPerMillion {
            input: 0.25,
            cache_write: 0.25,
            cache_read: 0.025,
            output: 2.0,
        })
    } else if matches_family(m, "gpt-5-pro") {
        Some(RatesPerMillion {
            input: 15.0,
            cache_write: 15.0,
            cache_read: 15.0,
            output: 120.0,
        })
    } else if matches_family(m, "gpt-5") {
        Some(RatesPerMillion {
            input: 1.25,
            cache_write: 1.25,
            cache_read: 0.125,
            output: 10.0,
        })
    } else if matches_family(m, "gpt-4.1-nano") {
        Some(RatesPerMillion {
            input: 0.10,
            cache_write: 0.10,
            cache_read: 0.025,
            output: 0.40,
        })
    } else if matches_family(m, "gpt-4.1-mini") {
        Some(RatesPerMillion {
            input: 0.40,
            cache_write: 0.40,
            cache_read: 0.10,
            output: 1.60,
        })
    } else if matches_family(m, "gpt-4.1") {
        Some(RatesPerMillion {
            input: 2.0,
            cache_write: 2.0,
            cache_read: 0.50,
            output: 8.0,
        })
    } else if matches_family(m, "gpt-4o-mini") {
        Some(RatesPerMillion {
            input: 0.15,
            cache_write: 0.15,
            cache_read: 0.075,
            output: 0.60,
        })
    } else if matches_family(m, "gpt-4o") {
        Some(RatesPerMillion {
            input: 2.50,
            cache_write: 2.50,
            cache_read: 1.25,
            output: 10.0,
        })
    } else if matches_family(m, "o4-mini") {
        Some(RatesPerMillion {
            input: 1.10,
            cache_write: 1.10,
            cache_read: 0.275,
            output: 4.40,
        })
    } else if matches_family(m, "o3-pro") {
        Some(RatesPerMillion {
            input: 20.0,
            cache_write: 20.0,
            cache_read: 20.0,
            output: 80.0,
        })
    } else if matches_family(m, "o3-mini") {
        Some(RatesPerMillion {
            input: 1.10,
            cache_write: 1.10,
            cache_read: 0.55,
            output: 4.40,
        })
    } else if matches_family(m, "o3") {
        Some(RatesPerMillion {
            input: 2.0,
            cache_write: 2.0,
            cache_read: 0.50,
            output: 8.0,
        })
    } else {
        None
    }
}

/// Approximate USD cost for a BYO Anthropic or OpenAI model from public list
/// rates, accounting for uncached input, cache-write, cache-read, and output
/// tokens.
///
/// Returns `None` for [`Provider::SparksmithAccount`] (which uses exact EUR
/// prepaid credits) and for unrecognized or local models.
pub fn estimate_byo_usd(provider: Provider, model: &str, usage: &Usage) -> Option<f64> {
    let normalized = model.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let rates = match provider {
        Provider::SparksmithAccount => return None,
        Provider::Anthropic => anthropic_rates(&normalized)?,
        Provider::OpenAiCompatible => {
            openai_rates(&normalized).or_else(|| anthropic_rates(&normalized))?
        }
    };
    const PER_MILLION: f64 = 1_000_000.0;
    let usd = (usage.input_tokens as f64 * rates.input
        + usage.cache_write_tokens as f64 * rates.cache_write
        + usage.cache_read_tokens as f64 * rates.cache_read
        + usage.output_tokens as f64 * rates.output)
        / PER_MILLION;
    Some(usd)
}

/// Format an estimated BYO USD amount with an explicit approximate marker
/// (e.g. `"~$0.14 est."`, `"~<$0.01 est."`).
pub fn format_usd_estimate(usd: f64) -> String {
    if !usd.is_finite() || usd <= 0.0 {
        "~$0.00 est.".to_owned()
    } else if usd < 0.01 {
        "~<$0.01 est.".to_owned()
    } else {
        format!("~${usd:.2} est.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_adds_all_four_reported_token_kinds() {
        let usage = Usage {
            input_tokens: 1_000,
            output_tokens: 2_000,
            cache_write_tokens: 100_000,
            cache_read_tokens: 1_000_000,
            reasoning_tokens: 0,
        };
        let mut total = Usage::default();
        total.add(&usage);
        total.add(&usage);
        assert_eq!(total.prompt(), 2 * 1_101_000);
        assert_eq!(total.output_tokens, 4_000);
    }

    #[test]
    fn estimate_byo_usd_returns_none_for_sparksmith_account_and_unknown_models() {
        let usage = Usage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_write_tokens: 50_000,
            cache_read_tokens: 200_000,
            reasoning_tokens: 0,
        };
        // Sparksmith account uses exact EUR credits — never USD estimates, even on known model names.
        assert_eq!(
            estimate_byo_usd(Provider::SparksmithAccount, "zai-org/GLM-5.3", &usage),
            None
        );
        assert_eq!(
            estimate_byo_usd(Provider::SparksmithAccount, "claude-sonnet-4-5", &usage),
            None
        );
        assert_eq!(
            estimate_byo_usd(Provider::SparksmithAccount, "gpt-4.1", &usage),
            None
        );
        // Unknown / local Ollama models never guess fake prices.
        for model in [
            "",
            "scripted",
            "llama3.2",
            "qwen2.5-coder:32b",
            "deepseek-r1:14b",
            "o3000-local",
            "claude-unknown-99",
        ] {
            assert_eq!(
                estimate_byo_usd(Provider::OpenAiCompatible, model, &usage),
                None,
                "{model}"
            );
        }
        assert_eq!(
            estimate_byo_usd(Provider::Anthropic, "gpt-4o", &usage),
            None
        );
    }

    #[test]
    fn estimate_byo_usd_accounts_for_all_token_buckets_across_known_families()
    -> Result<(), &'static str> {
        let usage = Usage {
            input_tokens: 100_000,
            cache_write_tokens: 40_000,
            cache_read_tokens: 200_000,
            output_tokens: 10_000,
            reasoning_tokens: 4_000, // subset of output_tokens, must not be double-counted
        };
        // Claude Sonnet 4.5: 0.1*3 + 0.04*3.75 + 0.2*0.30 + 0.01*15 = 0.30 + 0.15 + 0.06 + 0.15 = 0.66
        let sonnet = estimate_byo_usd(Provider::Anthropic, "claude-sonnet-4-5-20250929", &usage)
            .ok_or("sonnet estimate")?;
        assert!((sonnet - 0.66).abs() < 1e-9, "{sonnet}");

        // Claude Opus 5.5 / 4.5: 0.1*5 + 0.04*6.25 + 0.2*0.50 + 0.01*25 = 0.50 + 0.25 + 0.10 + 0.25 = 1.10
        let opus5 = estimate_byo_usd(Provider::Anthropic, "claude-opus-5-5", &usage)
            .ok_or("opus5 estimate")?;
        assert!((opus5 - 1.10).abs() < 1e-9, "{opus5}");

        // Claude Opus 4.1: 0.1*15 + 0.04*18.75 + 0.2*1.5 + 0.01*75 = 1.50 + 0.75 + 0.30 + 0.75 = 3.30
        let opus4 = estimate_byo_usd(Provider::Anthropic, "claude-opus-4-1", &usage)
            .ok_or("opus4 estimate")?;
        assert!((opus4 - 3.30).abs() < 1e-9, "{opus4}");

        // Claude Haiku 4.5: 0.1*1 + 0.04*1.25 + 0.2*0.10 + 0.01*5 = 0.10 + 0.05 + 0.02 + 0.05 = 0.22
        let haiku = estimate_byo_usd(Provider::Anthropic, "claude-haiku-4-5", &usage)
            .ok_or("haiku estimate")?;
        assert!((haiku - 0.22).abs() < 1e-9, "{haiku}");

        // OpenAI GPT-5 (no cache writes): 0.1*1.25 + 0.2*0.125 + 0.01*10 = 0.125 + 0.025 + 0.10 = 0.25
        let openai_usage = Usage {
            cache_write_tokens: 0,
            ..usage
        };
        let gpt5 = estimate_byo_usd(Provider::OpenAiCompatible, "gpt-5", &openai_usage)
            .ok_or("gpt5 estimate")?;
        assert!((gpt5 - 0.25).abs() < 1e-9, "{gpt5}");

        // OpenAI GPT-4.1: 0.1*2 + 0.2*0.5 + 0.01*8 = 0.20 + 0.10 + 0.08 = 0.38
        let gpt41 = estimate_byo_usd(Provider::OpenAiCompatible, "gpt-4.1", &openai_usage)
            .ok_or("gpt41 estimate")?;
        assert!((gpt41 - 0.38).abs() < 1e-9, "{gpt41}");

        // OpenAI GPT-4o: 0.1*2.5 + 0.2*1.25 + 0.01*10 = 0.25 + 0.25 + 0.10 = 0.60
        let gpt4o = estimate_byo_usd(
            Provider::OpenAiCompatible,
            "gpt-4o-2024-11-20",
            &openai_usage,
        )
        .ok_or("gpt4o estimate")?;
        assert!((gpt4o - 0.60).abs() < 1e-9, "{gpt4o}");

        // OpenAI o3 / o4-mini
        let o3 = estimate_byo_usd(Provider::OpenAiCompatible, "o3", &openai_usage)
            .ok_or("o3 estimate")?;
        assert!((o3 - 0.38).abs() < 1e-9, "{o3}");
        let o4_mini = estimate_byo_usd(Provider::OpenAiCompatible, "o4-mini", &openai_usage)
            .ok_or("o4mini estimate")?;
        // 0.1*1.1 + 0.2*0.275 + 0.01*4.4 = 0.11 + 0.055 + 0.044 = 0.209
        assert!((o4_mini - 0.209).abs() < 1e-9, "{o4_mini}");
        Ok(())
    }

    #[test]
    fn format_usd_estimate_formats_small_and_normal_amounts() {
        assert_eq!(format_usd_estimate(0.0), "~$0.00 est.");
        assert_eq!(format_usd_estimate(0.0004), "~<$0.01 est.");
        assert_eq!(format_usd_estimate(0.0099), "~<$0.01 est.");
        assert_eq!(format_usd_estimate(0.01), "~$0.01 est.");
        assert_eq!(format_usd_estimate(0.142), "~$0.14 est.");
        assert_eq!(format_usd_estimate(1.5), "~$1.50 est.");
    }
}
