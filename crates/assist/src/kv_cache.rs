//! Generic KV-cache hit-rate preflight diagnostic, rolling per-provider/tier
//! telemetry tracker, and prompt-prefix stability verification.
//!
//! Works against any OpenAI-compatible (vLLM, SGLang, llama.cpp, OpenAI,
//! OpenRouter, `ai.sparksmith.io`) or Anthropic Messages endpoint with zero
//! host- or model-specific hardcoding.
use crate::Result;
use crate::model::reasoning::Reasoning;
use crate::model::{Message, ModelBackend, ModelRequest, Part, Role, ToolSpec};
use crate::usage::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

/// Minimum prompt tokens on turn >= 2 before a `cached_tokens == 0` response
/// counts toward a zero-cache-hit warning streak (below ~1024 tokens, many
/// servers intentionally skip prefix caching).
pub const DEFAULT_MIN_CACHEABLE_PROMPT_TOKENS: u64 = 1_024;
/// Consecutive multi-turn responses with `cached_tokens == 0` before emitting
/// a loud structured diagnostic warning.
pub const DEFAULT_WARN_AFTER_ZERO_TURNS: u32 = 3;
/// Default rolling window size (turns) for live hit-rate tracking.
pub const DEFAULT_ROLLING_WINDOW: usize = 16;
/// Minimum probe-2 hit rate (%) considered healthy during preflight.
pub const HEALTHY_PREFLIGHT_HIT_RATE_PCT: f64 = 50.0;
/// Output tokens allowed per preflight probe request.
pub const PREFLIGHT_PROBE_OUTPUT_TOKENS: u32 = 16;

/// Whether a server explicitly reported cached prompt tokens or omitted the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KvCacheField {
    /// Server reported a cached-token count (may be `0`, proving zero cache hits).
    Reported { tokens: u64 },
    /// Server omitted all recognized cache-read fields from its response payload.
    Omitted,
}

impl KvCacheField {
    pub fn tokens(self) -> u64 {
        match self {
            Self::Reported { tokens } => tokens,
            Self::Omitted => 0,
        }
    }

    pub fn is_reported(self) -> bool {
        matches!(self, Self::Reported { .. })
    }
}

/// Extract cached prompt tokens from any recognized OpenAI-compatible,
/// Anthropic Messages, vLLM, SGLang, or llama.cpp JSON response shape.
///
/// Recognized paths (checked in order):
/// 1. `usage.prompt_tokens_details.cached_tokens` (OpenAI / vLLM / SGLang)
/// 2. `usage.cache_read_input_tokens` (Anthropic Messages / compatible proxies)
/// 3. `usage.prompt_cache_hit_tokens` (SGLang / OpenAI-compatible caches)
/// 4. `usage.cached_tokens` (flat OpenAI-compatible servers)
/// 5. `timings.cache_n` (llama.cpp `llama-server`)
pub fn parse_cached_tokens(response: &Value) -> KvCacheField {
    let usage = &response["usage"];
    let found = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| usage["cache_read_input_tokens"].as_u64())
        .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| usage["cached_tokens"].as_u64())
        .or_else(|| response["timings"]["cache_n"].as_u64());
    match found {
        Some(tokens) => KvCacheField::Reported { tokens },
        None => KvCacheField::Omitted,
    }
}

/// Outcome of the two-probe KV-cache preflight diagnostic.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum KvCacheVerdict {
    /// Second probe achieved a healthy cache hit rate (`>= 50%`).
    Healthy { hit_rate_pct: f64 },
    /// Second probe saw some cached tokens, but below the healthy threshold.
    LowHitRate { hit_rate_pct: f64 },
    /// Second probe reported `0` cached tokens despite an identical prefix.
    ZeroCacheHits,
    /// Server returned no usage telemetry (`usage_estimated == true`), so KV
    /// cache hit rate could not be verified directly.
    TelemetryOmitted,
}

impl KvCacheVerdict {
    pub fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Healthy { .. } => "healthy",
            Self::LowHitRate { .. } => "low_hit_rate",
            Self::ZeroCacheHits => "zero_cache_hits",
            Self::TelemetryOmitted => "telemetry_omitted",
        }
    }
}

/// Structured result of [`preflight_kv_cache`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvCachePreflight {
    pub model: String,
    pub verdict: KvCacheVerdict,
    pub probe1_prompt_tokens: u64,
    pub probe1_cached_tokens: u64,
    pub probe1_ms: u64,
    pub probe2_prompt_tokens: u64,
    pub probe2_cached_tokens: u64,
    pub probe2_ms: u64,
    pub hit_rate_pct: f64,
    /// Prefix SHA-256 shared by both probes, proving the client sent a stable prefix.
    pub shared_prefix_sha256: String,
    /// Actionable operator warning when verdict is not [`KvCacheVerdict::Healthy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Deterministic shared system prompt (~1,200+ tokens) used by
/// [`preflight_kv_cache`] so the shared prefix comfortably clears standard
/// 1,024-token prefix-cache block thresholds across OpenAI, Anthropic, vLLM,
/// SGLang, and llama.cpp servers.
pub fn preflight_shared_prefix() -> String {
    const BLOCK: &str = "Sparksmith KV-cache preflight reference block: verify deterministic \
        prompt-prefix stability across consecutive turns without volatile timestamps, random \
        identifiers, or reordered tool definitions. PCB design checks cover schematic ERC, \
        netlist connectivity, clearance spacing, courtyard margins, via aspect ratios, thermal \
        relief spokes, differential pair coupling, reference plane return paths, and fabrication \
        output validation.\n";
    let mut out = String::with_capacity(BLOCK.len() * 22);
    for idx in 1..=22 {
        out.push_str(&format!("[section-{idx:02}] {BLOCK}"));
    }
    out
}

/// Run a generic two-probe KV-cache preflight against `backend` using
/// [`preflight_shared_prefix`].
pub fn preflight_kv_cache(backend: &mut dyn ModelBackend) -> Result<KvCachePreflight> {
    let prefix = preflight_shared_prefix();
    preflight_kv_cache_with_prefix(backend, &prefix)
}

/// Run the two-probe KV-cache preflight against `backend` using a caller-supplied
/// deterministic `shared_system` prompt.
pub fn preflight_kv_cache_with_prefix(
    backend: &mut dyn ModelBackend,
    shared_system: &str,
) -> Result<KvCachePreflight> {
    let fp = PrefixFingerprint::compute(shared_system, &[]);
    let msg1 = [Message {
        role: Role::User,
        content: vec![Part::text("Preflight probe 1 of 2. Reply with OK.")],
    }];
    let msg2 = [Message {
        role: Role::User,
        content: vec![Part::text("Preflight probe 2 of 2. Reply with OK.")],
    }];

    let req1 = ModelRequest {
        system: shared_system,
        tools: &[],
        messages: &msg1,
        max_output_tokens: PREFLIGHT_PROBE_OUTPUT_TOKENS,
        timeout: None,
        reasoning: Some(Reasoning::Off),
        phase: None,
        ai_mode: None,
        hub_project: None,
    };
    let t1 = Instant::now();
    let r1 = backend.send(&req1)?;
    let probe1_ms = u64::try_from(t1.elapsed().as_millis()).unwrap_or(u64::MAX);

    let req2 = ModelRequest {
        system: shared_system,
        tools: &[],
        messages: &msg2,
        max_output_tokens: PREFLIGHT_PROBE_OUTPUT_TOKENS,
        timeout: None,
        reasoning: Some(Reasoning::Off),
        phase: None,
        ai_mode: None,
        hub_project: None,
    };
    let t2 = Instant::now();
    let r2 = backend.send(&req2)?;
    let probe2_ms = u64::try_from(t2.elapsed().as_millis()).unwrap_or(u64::MAX);

    let probe1_prompt = r1.usage.prompt();
    let probe2_prompt = r2.usage.prompt();
    let probe2_cached = r2.usage.cache_read_tokens;
    let hit_rate_pct = if probe2_prompt > 0 {
        round2(100.0 * (probe2_cached as f64) / (probe2_prompt as f64))
    } else {
        0.0
    };

    let (verdict, warning) = if r2.usage_estimated {
        (
            KvCacheVerdict::TelemetryOmitted,
            Some(format!(
                "KV-cache preflight: endpoint omitted usage counts (probe1={probe1_ms}ms, probe2={probe2_ms}ms); cannot verify prefix caching telemetry."
            )),
        )
    } else if probe2_cached == 0 {
        (
            KvCacheVerdict::ZeroCacheHits,
            Some(format!(
                "KV-cache preflight WARNING: 0 cached tokens on identical shared-prefix probe 2 ({probe2_prompt} prompt tokens, probe1={probe1_ms}ms, probe2={probe2_ms}ms). Verify server prefix-caching flags and usage.prompt_tokens_details.cached_tokens reporting."
            )),
        )
    } else if hit_rate_pct < HEALTHY_PREFLIGHT_HIT_RATE_PCT {
        (
            KvCacheVerdict::LowHitRate { hit_rate_pct },
            Some(format!(
                "KV-cache preflight WARNING: low prefix cache hit rate {hit_rate_pct:.1}% ({probe2_cached}/{probe2_prompt} tokens cached on probe 2)."
            )),
        )
    } else {
        (KvCacheVerdict::Healthy { hit_rate_pct }, None)
    };

    Ok(KvCachePreflight {
        model: r2.model,
        verdict,
        probe1_prompt_tokens: probe1_prompt,
        probe1_cached_tokens: r1.usage.cache_read_tokens,
        probe1_ms,
        probe2_prompt_tokens: probe2_prompt,
        probe2_cached_tokens: probe2_cached,
        probe2_ms,
        hit_rate_pct,
        shared_prefix_sha256: fp.prefix_sha256,
        warning,
    })
}

/// Kind of live KV-cache telemetry anomaly detected during a multi-turn run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvCacheAnomaly {
    ZeroCacheHitsStreak,
    HitRateCollapse,
    PrefixDrift,
}

/// Structured diagnostic emitted when KV-cache efficiency degrades or prefix
/// stability is violated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvCacheDiagnostic {
    pub anomaly: KvCacheAnomaly,
    pub provider: String,
    pub tier: String,
    pub turn: u32,
    pub rolling_hit_rate_pct: f64,
    pub cumulative_hit_rate_pct: f64,
    pub message: String,
}

/// Per-(provider, tier) rolling & cumulative KV-cache statistics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KvCacheBucketSummary {
    pub provider: String,
    pub tier: String,
    pub turns: u32,
    pub multi_turn_samples: u32,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub cumulative_hit_rate_pct: f64,
    pub rolling_hit_rate_pct: f64,
    pub zero_hit_streak: u32,
}

/// Full KV-cache telemetry snapshot across all observed providers and tiers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KvCacheSummary {
    pub overall_hit_rate_pct: f64,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub buckets: Vec<KvCacheBucketSummary>,
}

#[derive(Clone, Debug)]
struct BucketState {
    turns: u32,
    multi_turn_samples: u32,
    total_prompt_tokens: u64,
    total_cached_tokens: u64,
    zero_hit_streak: u32,
    peak_rolling_hit_rate_pct: f64,
    rolling: VecDeque<(u64, u64)>,
    last_warned_streak: u32,
    collapse_warned: bool,
}

impl BucketState {
    fn new(window: usize) -> Self {
        Self {
            turns: 0,
            multi_turn_samples: 0,
            total_prompt_tokens: 0,
            total_cached_tokens: 0,
            zero_hit_streak: 0,
            peak_rolling_hit_rate_pct: 0.0,
            rolling: VecDeque::with_capacity(window),
            last_warned_streak: 0,
            collapse_warned: false,
        }
    }

    fn cumulative_hit_rate_pct(&self) -> f64 {
        if self.total_prompt_tokens == 0 {
            0.0
        } else {
            round2(100.0 * (self.total_cached_tokens as f64) / (self.total_prompt_tokens as f64))
        }
    }

    fn rolling_hit_rate_pct(&self) -> f64 {
        let prompt: u64 = self.rolling.iter().map(|(p, _)| *p).sum();
        let cached: u64 = self.rolling.iter().map(|(_, c)| *c).sum();
        if prompt == 0 {
            0.0
        } else {
            round2(100.0 * (cached as f64) / (prompt as f64))
        }
    }
}

/// Live rolling prompt-prefix cache hit-rate tracker across providers and tiers.
#[derive(Clone, Debug)]
pub struct KvCacheTracker {
    window_size: usize,
    min_cacheable_prompt_tokens: u64,
    warn_after_zero_turns: u32,
    buckets: BTreeMap<(String, String), BucketState>,
}

impl Default for KvCacheTracker {
    fn default() -> Self {
        Self::new(
            DEFAULT_ROLLING_WINDOW,
            DEFAULT_MIN_CACHEABLE_PROMPT_TOKENS,
            DEFAULT_WARN_AFTER_ZERO_TURNS,
        )
    }
}

impl KvCacheTracker {
    pub fn new(
        window_size: usize,
        min_cacheable_prompt_tokens: u64,
        warn_after_zero_turns: u32,
    ) -> Self {
        Self {
            window_size: window_size.max(1),
            min_cacheable_prompt_tokens,
            warn_after_zero_turns: warn_after_zero_turns.max(1),
            buckets: BTreeMap::new(),
        }
    }

    /// Record one completed turn for `(provider, tier)` and return a structured
    /// diagnostic warning if `cached_tokens == 0` persists across multi-turn
    /// requests or if a previously warm cache collapses mid-session.
    pub fn record_turn(
        &mut self,
        provider: &str,
        tier: &str,
        turn: u32,
        usage: &Usage,
        usage_estimated: bool,
    ) -> Option<KvCacheDiagnostic> {
        let key = (provider.to_owned(), tier.to_owned());
        let window = self.window_size;
        let state = self
            .buckets
            .entry(key)
            .or_insert_with(|| BucketState::new(window));
        state.turns = state.turns.saturating_add(1);
        let prompt = usage.prompt();
        let cached = usage.cache_read_tokens;
        state.total_prompt_tokens = state.total_prompt_tokens.saturating_add(prompt);
        state.total_cached_tokens = state.total_cached_tokens.saturating_add(cached);

        // Turn 1 is cold by definition; evaluate cache hit health on multi-turn calls.
        if state.turns < 2 || usage_estimated || prompt < self.min_cacheable_prompt_tokens {
            return None;
        }
        state.multi_turn_samples = state.multi_turn_samples.saturating_add(1);
        if state.rolling.len() >= window {
            state.rolling.pop_front();
        }
        state.rolling.push_back((prompt, cached));

        let rolling_pct = state.rolling_hit_rate_pct();
        let cumulative_pct = state.cumulative_hit_rate_pct();
        if state.multi_turn_samples >= 2 && rolling_pct > state.peak_rolling_hit_rate_pct {
            state.peak_rolling_hit_rate_pct = rolling_pct;
        }

        if cached == 0 {
            state.zero_hit_streak = state.zero_hit_streak.saturating_add(1);
            let should_warn = state.zero_hit_streak >= self.warn_after_zero_turns
                && (state.last_warned_streak == 0
                    || state
                        .zero_hit_streak
                        .saturating_sub(state.last_warned_streak)
                        >= 10);
            if should_warn {
                state.last_warned_streak = state.zero_hit_streak;
                return Some(KvCacheDiagnostic {
                    anomaly: KvCacheAnomaly::ZeroCacheHitsStreak,
                    provider: provider.to_owned(),
                    tier: tier.to_owned(),
                    turn,
                    rolling_hit_rate_pct: rolling_pct,
                    cumulative_hit_rate_pct: cumulative_pct,
                    message: format!(
                        "KV-cache warning ({provider}/{tier}, turn {turn}): 0 cached tokens for {} consecutive multi-turn requests (latest prompt {prompt} tokens, rolling hit rate {rolling_pct:.1}%). Check upstream prefix-caching configuration or cached_tokens usage reporting.",
                        state.zero_hit_streak
                    ),
                });
            }
        } else {
            state.zero_hit_streak = 0;
            state.last_warned_streak = 0;
        }

        // Detect mid-session KV-cache collapse (previously >= 70% warm, dropped below 35%).
        if !state.collapse_warned
            && state.multi_turn_samples >= 4
            && state.peak_rolling_hit_rate_pct >= 70.0
            && rolling_pct < 35.0
        {
            state.collapse_warned = true;
            return Some(KvCacheDiagnostic {
                anomaly: KvCacheAnomaly::HitRateCollapse,
                provider: provider.to_owned(),
                tier: tier.to_owned(),
                turn,
                rolling_hit_rate_pct: rolling_pct,
                cumulative_hit_rate_pct: cumulative_pct,
                message: format!(
                    "KV-cache collapse ({provider}/{tier}, turn {turn}): rolling hit rate dropped from peak {:.1}% to {rolling_pct:.1}% (cumulative {cumulative_pct:.1}%). Check for mid-step prompt mutation or aggressive context folding.",
                    state.peak_rolling_hit_rate_pct
                ),
            });
        }
        None
    }

    /// Snapshot cumulative and rolling KV-cache hit rates across all buckets.
    pub fn summary(&self) -> KvCacheSummary {
        let mut total_prompt = 0u64;
        let mut total_cached = 0u64;
        let mut buckets = Vec::with_capacity(self.buckets.len());
        for ((provider, tier), st) in &self.buckets {
            total_prompt = total_prompt.saturating_add(st.total_prompt_tokens);
            total_cached = total_cached.saturating_add(st.total_cached_tokens);
            buckets.push(KvCacheBucketSummary {
                provider: provider.clone(),
                tier: tier.clone(),
                turns: st.turns,
                multi_turn_samples: st.multi_turn_samples,
                total_prompt_tokens: st.total_prompt_tokens,
                total_cached_tokens: st.total_cached_tokens,
                cumulative_hit_rate_pct: st.cumulative_hit_rate_pct(),
                rolling_hit_rate_pct: st.rolling_hit_rate_pct(),
                zero_hit_streak: st.zero_hit_streak,
            });
        }
        let overall_hit_rate_pct = if total_prompt == 0 {
            0.0
        } else {
            round2(100.0 * (total_cached as f64) / (total_prompt as f64))
        };
        KvCacheSummary {
            overall_hit_rate_pct,
            total_prompt_tokens: total_prompt,
            total_cached_tokens: total_cached,
            buckets,
        }
    }
}

/// Deterministic SHA-256 fingerprint of the static prompt prefix (system prompt
/// and ordered tool specifications). Any drift between turns invalidates
/// upstream KV prefix caches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixFingerprint {
    pub system_sha256: String,
    pub tools_sha256: String,
    pub prefix_sha256: String,
}

impl PrefixFingerprint {
    pub fn compute(system: &str, tools: &[ToolSpec]) -> Self {
        let system_sha256 = sha256_hex(system.as_bytes());
        let tools_bytes = serde_json::to_vec(tools).unwrap_or_default();
        let tools_sha256 = sha256_hex(&tools_bytes);
        let mut combined = Sha256::new();
        combined.update(system.as_bytes());
        combined.update([0u8]);
        combined.update(&tools_bytes);
        let prefix_sha256 = hex_of(&combined.finalize());
        Self {
            system_sha256,
            tools_sha256,
            prefix_sha256,
        }
    }
}

/// Verifies across consecutive turns that the static prompt prefix (system prompt
/// and tool definitions) never silently mutates (e.g. from volatile timestamps,
/// UUIDs, or unstable map ordering).
#[derive(Clone, Debug, Default)]
pub struct PrefixStabilityGuard {
    baseline: Option<PrefixFingerprint>,
}

impl PrefixStabilityGuard {
    /// Record turn `turn`'s `(system, tools)` prefix. Returns a diagnostic if
    /// the static prefix mutated relative to turn 1.
    pub fn check(
        &mut self,
        provider: &str,
        tier: &str,
        turn: u32,
        system: &str,
        tools: &[ToolSpec],
    ) -> Option<KvCacheDiagnostic> {
        let current = PrefixFingerprint::compute(system, tools);
        match &self.baseline {
            None => {
                self.baseline = Some(current);
                None
            }
            Some(base) if *base == current => None,
            Some(base) => {
                let what = if base.system_sha256 != current.system_sha256
                    && base.tools_sha256 != current.tools_sha256
                {
                    "system prompt and tool definitions"
                } else if base.system_sha256 != current.system_sha256 {
                    "system prompt"
                } else {
                    "tool definitions"
                };
                Some(KvCacheDiagnostic {
                    anomaly: KvCacheAnomaly::PrefixDrift,
                    provider: provider.to_owned(),
                    tier: tier.to_owned(),
                    turn,
                    rolling_hit_rate_pct: 0.0,
                    cumulative_hit_rate_pct: 0.0,
                    message: format!(
                        "Prompt prefix stability warning ({provider}/{tier}, turn {turn}): {what} changed mid-session, invalidating KV prefix cache."
                    ),
                })
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_of(&Sha256::digest(bytes))
}

fn hex_of(digest: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelProfile, anthropic, openai, wire::ScriptedWire};
    use serde_json::json;

    #[test]
    fn parse_cached_tokens_supports_openai_anthropic_llamacpp_vllm_and_sglang() {
        // 1. OpenAI / vLLM standard shape
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {
                    "prompt_tokens": 4096,
                    "completion_tokens": 128,
                    "prompt_tokens_details": {"cached_tokens": 3840}
                }
            })),
            KvCacheField::Reported { tokens: 3840 }
        );
        // 2. Anthropic Messages API shape
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {
                    "input_tokens": 256,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 12000,
                    "output_tokens": 200
                }
            })),
            KvCacheField::Reported { tokens: 12000 }
        );
        // 3. SGLang / DeepSeek OpenAI-compatible shape
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {
                    "prompt_tokens": 5000,
                    "prompt_cache_hit_tokens": 4500,
                    "prompt_cache_miss_tokens": 500
                }
            })),
            KvCacheField::Reported { tokens: 4500 }
        );
        // 4. llama.cpp llama-server timings.cache_n shape
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {"prompt_tokens": 8000, "completion_tokens": 64},
                "timings": {"cache_n": 7680, "prompt_n": 320}
            })),
            KvCacheField::Reported { tokens: 7680 }
        );
        // 5. Explicit zero reported vs field omitted
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {
                    "prompt_tokens": 4096,
                    "prompt_tokens_details": {"cached_tokens": 0}
                }
            })),
            KvCacheField::Reported { tokens: 0 }
        );
        assert_eq!(
            parse_cached_tokens(&json!({
                "usage": {"prompt_tokens": 4096, "completion_tokens": 64}
            })),
            KvCacheField::Omitted
        );
    }

    #[test]
    fn preflight_detects_healthy_zero_hit_and_omitted_endpoints() -> Result<()> {
        // Healthy endpoint (probe 2 caches 90% of prompt)
        let healthy_wire = ScriptedWire::new(vec![
            json!({"model": "local-a", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 1200, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 0}}}),
            json!({"model": "local-a", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 1200, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 1080}}}),
        ]);
        let mut backend = openai::OpenAiBackend::new(
            ModelProfile::openai_compatible("local-a", 32_768),
            healthy_wire,
        );
        let res = preflight_kv_cache(&mut backend)?;
        assert!(res.verdict.is_healthy());
        assert_eq!(res.probe2_cached_tokens, 1080);
        assert!((res.hit_rate_pct - 90.0).abs() < 0.01);
        assert!(res.warning.is_none());

        // Zero-hit endpoint (probe 2 reports 0 cached tokens -> loud warning)
        let zero_wire = ScriptedWire::new(vec![
            json!({"model": "local-b", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 1200, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 0}}}),
            json!({"model": "local-b", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 1200, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 0}}}),
        ]);
        let mut backend = openai::OpenAiBackend::new(
            ModelProfile::openai_compatible("local-b", 32_768),
            zero_wire,
        );
        let res = preflight_kv_cache(&mut backend)?;
        assert_eq!(res.verdict, KvCacheVerdict::ZeroCacheHits);
        assert!(res.warning.is_some());

        // Telemetry-omitted endpoint (no usage block at all -> TelemetryOmitted)
        let omitted_wire = ScriptedWire::new(vec![
            json!({"model": "local-c", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}]}),
            json!({"model": "local-c", "choices": [{"message": {"content": "OK"}, "finish_reason": "stop"}]}),
        ]);
        let mut backend = openai::OpenAiBackend::new(
            ModelProfile::openai_compatible("local-c", 32_768),
            omitted_wire,
        );
        let res = preflight_kv_cache(&mut backend)?;
        assert_eq!(res.verdict, KvCacheVerdict::TelemetryOmitted);
        assert!(res.warning.is_some());
        Ok(())
    }

    #[test]
    fn tracker_warns_on_zero_cache_streak_and_mid_session_collapse() -> Result<()> {
        // 1. Zero-cache streak across multi-turn session triggers on turn 4 (3rd multi-turn sample).
        let mut tracker = KvCacheTracker::default();
        let zero_usage = Usage {
            input_tokens: 4_000,
            output_tokens: 100,
            cache_write_tokens: 0,
            cache_read_tokens: 0,
            reasoning_tokens: 0,
        };
        assert!(
            tracker
                .record_turn("openai", "sovereign", 1, &zero_usage, false)
                .is_none()
        );
        assert!(
            tracker
                .record_turn("openai", "sovereign", 2, &zero_usage, false)
                .is_none()
        );
        assert!(
            tracker
                .record_turn("openai", "sovereign", 3, &zero_usage, false)
                .is_none()
        );
        let diag = tracker
            .record_turn("openai", "sovereign", 4, &zero_usage, false)
            .ok_or_else(|| crate::Error::Config("expected zero-hit streak warning".into()))?;
        assert_eq!(diag.anomaly, KvCacheAnomaly::ZeroCacheHitsStreak);
        assert_eq!(diag.rolling_hit_rate_pct, 0.0);

        // 2. Warm cache collapsing mid-session triggers HitRateCollapse.
        let mut tracker2 = KvCacheTracker::new(4, 1_024, 5);
        let warm = Usage {
            input_tokens: 400,
            output_tokens: 100,
            cache_write_tokens: 0,
            cache_read_tokens: 3_600,
            reasoning_tokens: 0,
        };
        let cold = Usage {
            input_tokens: 3_900,
            output_tokens: 100,
            cache_write_tokens: 0,
            cache_read_tokens: 100,
            reasoning_tokens: 0,
        };
        // Turn 1 (cold), Turns 2..4 (warm 90%)
        assert!(
            tracker2
                .record_turn("anthropic", "frontier", 1, &warm, false)
                .is_none()
        );
        assert!(
            tracker2
                .record_turn("anthropic", "frontier", 2, &warm, false)
                .is_none()
        );
        assert!(
            tracker2
                .record_turn("anthropic", "frontier", 3, &warm, false)
                .is_none()
        );
        assert!(
            tracker2
                .record_turn("anthropic", "frontier", 4, &warm, false)
                .is_none()
        );
        // Sudden collapse on turns 5..7 (rolling window of 4 drops below 35%)
        let mut collapsed = None;
        for t in 5..=8 {
            if let Some(d) = tracker2.record_turn("anthropic", "frontier", t, &cold, false) {
                collapsed = Some(d);
                break;
            }
        }
        let collapsed =
            collapsed.ok_or_else(|| crate::Error::Config("expected hit-rate collapse".into()))?;
        assert_eq!(collapsed.anomaly, KvCacheAnomaly::HitRateCollapse);
        assert!(collapsed.rolling_hit_rate_pct < 35.0);
        let summary = tracker2.summary();
        assert_eq!(summary.buckets.len(), 1);
        assert_eq!(summary.buckets[0].provider, "anthropic");
        assert_eq!(summary.buckets[0].tier, "frontier");
        Ok(())
    }

    #[test]
    fn prompt_and_tool_prefix_is_byte_identical_across_turns() -> Result<()> {
        let tools = crate::verbs::tools();
        let system = "Deterministic engineering system prompt.";
        let mut guard = PrefixStabilityGuard::default();

        // Repeated calls to `verbs::tools()` must serialize identically across turns.
        let tools_turn2 = crate::verbs::tools();
        assert!(
            guard
                .check("openai", "sovereign", 1, system, &tools)
                .is_none()
        );
        assert!(
            guard
                .check("openai", "sovereign", 2, system, &tools_turn2)
                .is_none()
        );

        // Verify serialized OpenAI & Anthropic wire request prefixes stay byte-identical
        // when appending new conversation turns.
        let m1 = vec![Message {
            role: Role::User,
            content: vec![Part::text("Step 1")],
        }];
        let mut m2 = m1.clone();
        m2.push(Message {
            role: Role::Assistant,
            content: vec![Part::text("Working")],
        });
        m2.push(Message {
            role: Role::User,
            content: vec![Part::text("Step 2")],
        });

        let oa_profile = ModelProfile::openai_compatible("local", 65_536);
        let oa1 = openai::request_body(
            &oa_profile,
            &ModelRequest {
                system,
                tools: &tools,
                messages: &m1,
                max_output_tokens: 1024,
                timeout: None,
                reasoning: None,
                phase: None,
                ai_mode: None,
                hub_project: None,
            },
            false,
        )?;
        let oa2 = openai::request_body(
            &oa_profile,
            &ModelRequest {
                system,
                tools: &tools_turn2,
                messages: &m2,
                max_output_tokens: 1024,
                timeout: None,
                reasoning: None,
                phase: None,
                ai_mode: None,
                hub_project: None,
            },
            false,
        )?;
        assert_eq!(
            serde_json::to_string(&oa1["tools"])?,
            serde_json::to_string(&oa2["tools"])?
        );
        assert_eq!(
            serde_json::to_string(&oa1["messages"][0])?,
            serde_json::to_string(&oa2["messages"][0])?
        );
        assert_eq!(
            serde_json::to_string(&oa1["messages"][1])?,
            serde_json::to_string(&oa2["messages"][1])?
        );

        let an_profile = ModelProfile::anthropic("claude-opus-5-5");
        let an1 = anthropic::request_body(
            &an_profile,
            &ModelRequest {
                system,
                tools: &tools,
                messages: &m1,
                max_output_tokens: 1024,
                timeout: None,
                reasoning: None,
                phase: None,
                ai_mode: None,
                hub_project: None,
            },
        );
        let an2 = anthropic::request_body(
            &an_profile,
            &ModelRequest {
                system,
                tools: &tools_turn2,
                messages: &m2,
                max_output_tokens: 1024,
                timeout: None,
                reasoning: None,
                phase: None,
                ai_mode: None,
                hub_project: None,
            },
        );
        assert_eq!(
            serde_json::to_string(&an1["system"])?,
            serde_json::to_string(&an2["system"])?
        );
        assert_eq!(
            serde_json::to_string(&an1["tools"])?,
            serde_json::to_string(&an2["tools"])?
        );
        assert_eq!(
            serde_json::to_string(&an1["messages"][0])?,
            serde_json::to_string(&an2["messages"][0])?
        );

        // Mutating system prompt mid-session must be caught immediately by PrefixStabilityGuard.
        let drift = guard
            .check(
                "openai",
                "sovereign",
                3,
                "Mutated system prompt 2026-12-13",
                &tools,
            )
            .ok_or_else(|| crate::Error::Config("expected prefix drift warning".into()))?;
        assert_eq!(drift.anomaly, KvCacheAnomaly::PrefixDrift);
        Ok(())
    }
}
