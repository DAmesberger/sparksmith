//! Built-in "Sparksmith account" AI provider: reads prepaid credit balance and
//! monthly spend from `GET /v1/account/ai` (`sparksmith-parts-contract` 1.4),
//! formats nano-euro amounts without float rounding, enforces the Alpha 3
//! credit gate (`allowed && balance_neur > 0`), and translates `ai.*` /
//! `account.suspended` error codes into clear user wording.
use super::keys::Secret;
use super::{AiPrivacyMode, Endpoint};
use crate::http::{Agents, Next, Silence};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
pub use sparksmith_hub_contract::ai::{AccountAi, NANO_PER_EURO};
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::status::{ErrorBody, codes};

/// Default base URL of the Sparksmith built-in AI relay.
pub const SPARKSMITH_AI_BASE_URL: &str = "https://ai.sparksmith.io/v1";
/// Default model selected by the relay when the client asks for built-in AI.
pub const SPARKSMITH_AI_MODEL: &str = "auto";
/// Optional environment override for the built-in AI relay URL (staging/testing).
pub const SPARKSMITH_AI_URL_ENV: &str = "SPARKSMITH_AI_URL";
/// Declared context window of the built-in relay's default model.
pub const SPARKSMITH_AI_CONTEXT: u64 = 131_072;
/// Maximum response body read from `GET /v1/account/ai`.
const MAX_ACCOUNT_AI_BYTES: u64 = 1024 * 1024;

/// Effective relay base URL: honors `SPARKSMITH_AI_URL` when set to a non-empty
/// string, else the configured URL (falling back to [`SPARKSMITH_AI_BASE_URL`]).
pub fn relay_base_url(configured: &str) -> String {
    #[cfg(not(test))]
    if let Ok(env_url) = std::env::var(SPARKSMITH_AI_URL_ENV) {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches('/').to_owned();
        }
    }
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        SPARKSMITH_AI_BASE_URL.to_owned()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    }
}

/// Probes `GET /v1/models` on the Sparksmith AI relay to resolve the effective
/// context window (honoring `mode_context_tokens` for `ai_mode` and falling
/// back to `max_model_len`, then [`SPARKSMITH_AI_CONTEXT`] if unreachable or
/// omitted).
pub fn resolve_context_tokens(
    relay_url: &str,
    token: Option<&Secret>,
    ai_mode: Option<AiPrivacyMode>,
    silence: Silence,
) -> u64 {
    use super::wire::{AuthStyle, HttpWire, Wire as _};
    let Ok(endpoint) = Endpoint::parse(&relay_base_url(relay_url)) else {
        return SPARKSMITH_AI_CONTEXT;
    };
    let Ok(mut wire) = HttpWire::new(endpoint, token.cloned(), AuthStyle::Bearer) else {
        return SPARKSMITH_AI_CONTEXT;
    };
    wire.set_silence(silence);
    super::context::read_for_mode(
        &mut wire,
        super::Provider::SparksmithAccount,
        SPARKSMITH_AI_MODEL,
        ai_mode,
    )
    .map_or(SPARKSMITH_AI_CONTEXT, |r| r.tokens)
}

/// Alpha 3 rollout gate (`docs/ai-relay.md`): built-in AI is enabled only for
/// accounts whose plan/standing allows AI and that have positive prepaid credit.
pub fn is_alpha3_enabled(ai: &AccountAi) -> bool {
    ai.allowed && ai.balance_neur > 0
}

/// Formats integer nano-euros (`10^-9` EUR) as human-readable euros using the
/// canonical rounding and formatting rules shared with Hub in
/// [`sparksmith_hub_contract::ai::format_eur`]:
/// - `5_000_000_000` -> `"€5.00"`
/// - `1_999_900_000` -> `"€2.00"` (nearest-cent half-up rounding)
/// - `19_900_000`    -> `"€0.02"`
/// - `8_300_000`     -> `"€0.0083"` (sub-cent keeps up to 4 decimals)
/// - `0`             -> `"€0.00"`
/// - `50_000`        -> `"< €0.0001"`
pub fn format_eur(neur: i64) -> String {
    sparksmith_hub_contract::ai::format_eur(neur)
}

/// Clear user-facing wording for Sparksmith AI relay / parts credit refusals.
/// Returns `None` for non-Sparksmith API errors so third-party provider errors
/// keep their existing wording.
pub fn explain_ai_error(status: u16, code: Option<&str>, server_message: &str) -> Option<String> {
    let clean = server_message.trim();
    let credit_message = || {
        if clean.is_empty() {
            "Not enough Sparksmith AI credit for this request. Add credit on your account page, or switch to another provider in Settings › AI."
                .to_owned()
        } else {
            format!(
                "{clean} Add credit on your account page, or switch to another provider in Settings › AI."
            )
        }
    };
    match code {
        Some(codes::AI_NOT_SIGNED_IN) => Some(
            "Sign in to your Sparksmith account in Settings › Libraries to use built-in AI."
                .to_owned(),
        ),
        Some(codes::AI_NO_CREDIT) => Some(credit_message()),
        Some(codes::AI_PLAN) => {
            Some("Your Sparksmith account plan does not include built-in AI.".to_owned())
        }
        Some(codes::AI_PLAN_MODE_LOCKED) => Some(if clean.is_empty() {
            "Your Sparksmith account plan locks built-in AI to EU Sovereign.".to_owned()
        } else {
            clean.to_owned()
        }),
        Some(codes::ACCOUNT_SUSPENDED) => Some(if clean.is_empty() {
            "Your Sparksmith account is suspended and cannot use built-in AI.".to_owned()
        } else {
            format!("Your Sparksmith account is suspended: {clean}")
        }),
        Some(codes::AI_UNAVAILABLE | codes::AI_UPSTREAM | codes::AI_UPSTREAM_CREDITS) => Some(
            "Sparksmith AI is temporarily unavailable; nothing was charged. Try again shortly."
                .to_owned(),
        ),
        Some(codes::RATE_LIMITED) if status == 429 => {
            Some("Sparksmith AI is temporarily busy. Try again shortly.".to_owned())
        }
        _ if status == 402 => Some(credit_message()),
        _ => None,
    }
}

/// Clear wording shown in Settings › AI when the account is signed out.
pub const SIGNED_OUT_NOTE: &str =
    "Sign in to your Sparksmith account to use built-in AI — no API key needed.";

/// Clear wording shown in Settings › AI when the account has zero credit.
pub const ZERO_CREDIT_NOTE: &str = "Your AI credit balance is €0.00 — built-in AI stops at zero. Add credit on your account page, or choose another provider above.";

/// Clear wording shown in Settings › AI when the account cannot use AI.
pub const NOT_ALLOWED_NOTE: &str =
    "Your Sparksmith account is not enabled for built-in AI right now.";

/// Fetches `GET /v1/account/ai` from `registry_url` using the signed-in bearer
/// `token`, enforcing HTTPS-or-loopback, no redirects, and silence limits.
pub fn fetch_account_ai(registry_url: &str, token: &Secret, silence: Silence) -> Result<AccountAi> {
    let endpoint = Endpoint::parse(registry_url)?;
    endpoint.check_key_allowed()?;
    let url = format!("{}{}", endpoint.base(), Route::AccountAi.path());
    let agents = Agents::new(endpoint.is_loopback());
    let bearer = format!("Bearer {}", token.expose());
    let token_clean = token.clone();
    let running = agents
        .start(move |agent, said| {
            let reply = fetch_once(agent, &url, &bearer, &token_clean, silence);
            let _ = said.send(reply);
        })
        .map_err(Error::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            res
        }
        Next::Cancelled => Err(Error::Http("the account credit check was stopped".into())),
        Next::Gone => Err(Error::Http(
            "the account credit check ended without an answer".into(),
        )),
    }
}

fn to_contract_mode(mode: AiPrivacyMode) -> sparksmith_hub_contract::ai::AiPrivacyMode {
    match mode {
        AiPrivacyMode::EuSovereign => sparksmith_hub_contract::ai::AiPrivacyMode::EuSovereign,
        AiPrivacyMode::EuHybrid => sparksmith_hub_contract::ai::AiPrivacyMode::EuHybrid,
        AiPrivacyMode::Frontier => sparksmith_hub_contract::ai::AiPrivacyMode::Frontier,
    }
}

fn from_contract_mode(mode: sparksmith_hub_contract::ai::AiPrivacyMode) -> AiPrivacyMode {
    match mode {
        sparksmith_hub_contract::ai::AiPrivacyMode::EuSovereign => AiPrivacyMode::EuSovereign,
        sparksmith_hub_contract::ai::AiPrivacyMode::EuHybrid => AiPrivacyMode::EuHybrid,
        sparksmith_hub_contract::ai::AiPrivacyMode::Frontier => AiPrivacyMode::Frontier,
    }
}

/// Account-level AI privacy mode (`GET/PUT /v1/account/ai/preferences`).
///
/// Mirrors [`sparksmith_hub_contract::ai::AccountAiPreferences`] fail-closed
/// semantics: `allowed_modes` is required on the wire and an empty list permits
/// NO modes (never treated as unrestricted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountAiPreferences {
    pub ai_mode: AiPrivacyMode,
    /// True when the account's plan locks AI routing to EU Sovereign only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan_locked_sovereign: bool,
    /// Required explicit allow-list of mode slugs permitted by the account's plan.
    /// An empty list permits NO modes (fail-closed).
    pub allowed_modes: Vec<String>,
}

impl Default for AccountAiPreferences {
    fn default() -> Self {
        Self {
            ai_mode: AiPrivacyMode::EuHybrid,
            plan_locked_sovereign: false,
            allowed_modes: Self::all_modes(),
        }
    }
}

impl AccountAiPreferences {
    /// Explicit list of all supported privacy mode wire identifiers.
    pub fn all_modes() -> Vec<String> {
        sparksmith_hub_contract::ai::AccountAiPreferences::all_modes()
    }

    /// Convert to the shared [`sparksmith_hub_contract::ai::AccountAiPreferences`] type.
    pub fn to_contract(&self) -> sparksmith_hub_contract::ai::AccountAiPreferences {
        sparksmith_hub_contract::ai::AccountAiPreferences {
            ai_mode: to_contract_mode(self.ai_mode),
            plan_locked_sovereign: self.plan_locked_sovereign,
            allowed_modes: self.allowed_modes.clone(),
        }
    }

    /// Convert from the shared [`sparksmith_hub_contract::ai::AccountAiPreferences`] type.
    pub fn from_contract(prefs: sparksmith_hub_contract::ai::AccountAiPreferences) -> Self {
        Self {
            ai_mode: from_contract_mode(prefs.ai_mode),
            plan_locked_sovereign: prefs.plan_locked_sovereign,
            allowed_modes: prefs.allowed_modes,
        }
    }

    /// Validate explicit policy semantics identically to `sparksmith-hub-contract`:
    /// rejects empty `allowed_modes`, unknown mode identifiers, plan-lock
    /// contradictions, and an `ai_mode` outside `allowed_modes`.
    pub fn check(&self) -> Result<()> {
        self.to_contract()
            .check()
            .map_err(|e| Error::Protocol(format!("invalid AI preferences policy: {e}")))
    }

    /// Whether `mode` is explicitly permitted under this account's plan lock and
    /// allow-list. Fails closed when `allowed_modes` is empty.
    pub fn is_mode_allowed(&self, mode: AiPrivacyMode) -> bool {
        self.to_contract().is_mode_allowed(to_contract_mode(mode))
    }
}

/// Explicit lifecycle state of an account's AI routing policy.
///
/// Unloaded (`Loading`) and failed/invalid (`Unavailable`) states are never
/// conflated with an unrestricted policy: all modes are disallowed until a
/// validated [`AccountAiPreferences`] policy is loaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AiPolicyState {
    /// Policy has not yet been loaded from Hub.
    #[default]
    Loading,
    /// Policy lookup failed, timed out, or returned an invalid/incomplete document.
    Unavailable(String),
    /// Validated policy loaded from Hub.
    Loaded(AccountAiPreferences),
}

impl AiPolicyState {
    /// Construct a policy state from a candidate [`AccountAiPreferences`],
    /// degrading invalid/incomplete documents into [`Self::Unavailable`].
    pub fn from_validated(prefs: AccountAiPreferences) -> Self {
        match prefs.check() {
            Ok(()) => Self::Loaded(prefs),
            Err(err) => Self::Unavailable(err.to_string()),
        }
    }

    /// Return the validated policy when loaded.
    pub fn as_loaded(&self) -> Option<&AccountAiPreferences> {
        match self {
            Self::Loaded(prefs) => Some(prefs),
            Self::Loading | Self::Unavailable(_) => None,
        }
    }

    /// Whether `mode` is explicitly permitted. Fails closed when `Loading` or `Unavailable`.
    pub fn is_mode_allowed(&self, mode: AiPrivacyMode) -> bool {
        matches!(self, Self::Loaded(prefs) if prefs.is_mode_allowed(mode))
    }

    /// Reason the policy is unavailable, when in [`Self::Unavailable`].
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable(reason) => Some(reason.as_str()),
            Self::Loading | Self::Loaded(_) => None,
        }
    }
}

/// Project-level AI privacy mode (`GET /v1/projects/{publisher}/{project}/ai/preferences`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAiPreferences {
    #[serde(default)]
    pub project_ai_mode: Option<AiPrivacyMode>,
    #[serde(default)]
    pub effective_ai_mode: AiPrivacyMode,
    #[serde(default)]
    pub locked_sovereign: bool,
    #[serde(default)]
    pub can_edit: bool,
}

/// Fetches `GET /v1/account/ai/preferences`.
pub fn fetch_ai_preferences(
    registry_url: &str,
    token: &Secret,
    silence: Silence,
) -> Result<AccountAiPreferences> {
    let endpoint = Endpoint::parse(registry_url)?;
    endpoint.check_key_allowed()?;
    let url = format!("{}/v1/account/ai/preferences", endpoint.base());
    let agents = Agents::new(endpoint.is_loopback());
    let bearer = format!("Bearer {}", token.expose());
    let token_clean = token.clone();
    let running = agents
        .start(move |agent, said| {
            let reply = get_json(agent, &url, &bearer, &token_clean, silence);
            let _ = said.send(reply);
        })
        .map_err(Error::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            let prefs: AccountAiPreferences = res?;
            prefs.check()?;
            Ok(prefs)
        }
        Next::Cancelled => Err(Error::Http("the AI preference check was stopped".into())),
        Next::Gone => Err(Error::Http(
            "the AI preference check ended without an answer".into(),
        )),
    }
}

/// Updates `PUT /v1/account/ai/preferences` with `ai_mode`.
pub fn update_ai_preferences(
    registry_url: &str,
    token: &Secret,
    ai_mode: AiPrivacyMode,
    silence: Silence,
) -> Result<AccountAiPreferences> {
    let endpoint = Endpoint::parse(registry_url)?;
    endpoint.check_key_allowed()?;
    let url = format!("{}/v1/account/ai/preferences", endpoint.base());
    let agents = Agents::new(endpoint.is_loopback());
    let bearer = format!("Bearer {}", token.expose());
    let token_clean = token.clone();
    let payload = sparksmith_hub_contract::ai::UpdateAccountAiPreferences {
        ai_mode: to_contract_mode(ai_mode),
    };
    let running = agents
        .start(move |agent, said| {
            let reply = put_json(agent, &url, &bearer, &token_clean, &payload, silence);
            let _ = said.send(reply);
        })
        .map_err(Error::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            let prefs: AccountAiPreferences = res?;
            prefs.check()?;
            Ok(prefs)
        }
        Next::Cancelled => Err(Error::Http("the AI preference update was stopped".into())),
        Next::Gone => Err(Error::Http(
            "the AI preference update ended without an answer".into(),
        )),
    }
}

/// Fetches `GET /v1/projects/{publisher}/{project}/ai/preferences`.
pub fn fetch_project_ai_preferences(
    registry_url: &str,
    token: &Secret,
    publisher: &str,
    project: &str,
    silence: Silence,
) -> Result<ProjectAiPreferences> {
    let endpoint = Endpoint::parse(registry_url)?;
    endpoint.check_key_allowed()?;
    let url = format!(
        "{}/v1/projects/{publisher}/{project}/ai/preferences",
        endpoint.base()
    );
    let agents = Agents::new(endpoint.is_loopback());
    let bearer = format!("Bearer {}", token.expose());
    let token_clean = token.clone();
    let running = agents
        .start(move |agent, said| {
            let reply = get_json(agent, &url, &bearer, &token_clean, silence);
            let _ = said.send(reply);
        })
        .map_err(Error::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            res
        }
        Next::Cancelled => Err(Error::Http(
            "the project AI preference check was stopped".into(),
        )),
        Next::Gone => Err(Error::Http(
            "the project AI preference check ended without an answer".into(),
        )),
    }
}

fn get_json<T: for<'de> Deserialize<'de>>(
    agent: &ureq::Agent,
    url: &str,
    bearer: &str,
    token: &Secret,
    silence: Silence,
) -> Result<T> {
    let after = silence.after;
    let mut response = agent
        .get(url)
        .config()
        .timeout_per_read(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .header("authorization", bearer)
        .header("accept", "application/json")
        .call()
        .map_err(|e| {
            if crate::http::silent(&e) {
                Error::Silent(silence.why("your Sparksmith account"))
            } else {
                Error::Http(token.redact(&e.to_string()))
            }
        })?;
    decode_account_response(&mut response, token)
}

fn put_json<B: Serialize, T: for<'de> Deserialize<'de>>(
    agent: &ureq::Agent,
    url: &str,
    bearer: &str,
    token: &Secret,
    body: &B,
    silence: Silence,
) -> Result<T> {
    let after = silence.after;
    let mut response = agent
        .put(url)
        .config()
        .timeout_per_read(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send_json(body)
        .map_err(|e| {
            if crate::http::silent(&e) {
                Error::Silent(silence.why("your Sparksmith account"))
            } else {
                Error::Http(token.redact(&e.to_string()))
            }
        })?;
    decode_account_response(&mut response, token)
}

fn decode_account_response<T: for<'de> Deserialize<'de>>(
    response: &mut ureq::http::Response<ureq::Body>,
    token: &Secret,
) -> Result<T> {
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_ACCOUNT_AI_BYTES)
        .read_to_string()
        .map_err(|e| Error::Http(token.redact(&e.to_string())))?;
    let clean = token.redact(&text);
    if (300..400).contains(&status) {
        return Err(Error::Api {
            status,
            message: "the online library redirected the account request".into(),
        });
    }
    if status >= 400 {
        let parsed = ErrorBody::read(clean.as_bytes());
        let code = (!parsed.error.code.is_empty()).then_some(parsed.error.code.as_str());
        let raw_msg = parsed.error.message.as_deref().unwrap_or(clean.as_str());
        let message = explain_ai_error(status, code, raw_msg).unwrap_or_else(|| {
            if raw_msg.trim().is_empty() {
                format!("the account request answered HTTP {status}")
            } else {
                raw_msg.trim().to_owned()
            }
        });
        return Err(Error::Api { status, message });
    }
    serde_json::from_str(&clean)
        .map_err(|e| Error::Protocol(format!("account AI reply is not valid JSON: {e}")))
}

fn fetch_once(
    agent: &ureq::Agent,
    url: &str,
    bearer: &str,
    token: &Secret,
    silence: Silence,
) -> Result<AccountAi> {
    let after = silence.after;
    let mut response = agent
        .get(url)
        .config()
        .timeout_per_read(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .header("authorization", bearer)
        .header("accept", "application/json")
        .call()
        .map_err(|e| {
            if crate::http::silent(&e) {
                Error::Silent(silence.why("your Sparksmith account"))
            } else {
                Error::Http(token.redact(&e.to_string()))
            }
        })?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_ACCOUNT_AI_BYTES)
        .read_to_string()
        .map_err(|e| Error::Http(token.redact(&e.to_string())))?;
    let clean = token.redact(&text);
    if (300..400).contains(&status) {
        return Err(Error::Api {
            status,
            message: "the online library redirected the account request".into(),
        });
    }
    if status >= 400 {
        let parsed = ErrorBody::read(clean.as_bytes());
        let code = (!parsed.error.code.is_empty()).then_some(parsed.error.code.as_str());
        let raw_msg = parsed.error.message.as_deref().unwrap_or(clean.as_str());
        let message = explain_ai_error(status, code, raw_msg).unwrap_or_else(|| {
            if raw_msg.trim().is_empty() {
                format!("the account credit check answered HTTP {status}")
            } else {
                raw_msg.trim().to_owned()
            }
        });
        return Err(Error::Api { status, message });
    }
    let decoded: AccountAi = serde_json::from_str(&clean)
        .map_err(|e| Error::Protocol(format!("account AI reply is not valid JSON: {e}")))?;
    let _ = NANO_PER_EURO;
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Message, ModelProfile, ModelRequest, Part, Role, StopReason, ToolSpec, connect_with_key,
    };
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    fn http_reply(status: &str, content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn fixture_server(
        replies: Vec<String>,
    ) -> Result<(String, std::thread::JoinHandle<Vec<String>>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let Some(mut stream) = crate::http::test_server::accept_within(
                    &listener,
                    crate::http::test_server::WAIT,
                ) else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
            seen
        });
        Ok((base, handle))
    }

    #[test]
    fn formats_nano_euros_without_rounding_loss() {
        for &(neur, expected) in sparksmith_hub_contract::ai::CREDIT_FORMAT_VECTORS {
            assert_eq!(format_eur(neur), expected, "format_eur({neur})");
        }
        // Explicitly verify F13 Hub/Desktop parity boundary values.
        assert_eq!(format_eur(8_300_000), "€0.0083");
        assert_eq!(format_eur(19_900_000), "€0.02");
        assert_eq!(format_eur(1_999_900_000), "€2.00");
    }

    #[test]
    fn ai_policy_validation_matches_hub_contract_fail_closed() -> Result<()> {
        // 1. Empty allowed_modes fails closed (never treated as unrestricted).
        let empty: AccountAiPreferences =
            serde_json::from_str(r#"{"ai_mode":"eu-hybrid","allowed_modes":[]}"#)?;
        assert!(!empty.is_mode_allowed(AiPrivacyMode::EuSovereign));
        assert!(!empty.is_mode_allowed(AiPrivacyMode::EuHybrid));
        assert!(!empty.is_mode_allowed(AiPrivacyMode::Frontier));
        assert!(empty.check().is_err());
        let state_from_empty = AiPolicyState::from_validated(empty);
        assert!(matches!(state_from_empty, AiPolicyState::Unavailable(_)));
        assert!(!state_from_empty.is_mode_allowed(AiPrivacyMode::Frontier));

        // 2. Omitted allowed_modes is rejected at deserialization.
        assert!(
            serde_json::from_str::<AccountAiPreferences>(r#"{"ai_mode":"eu-hybrid"}"#).is_err(),
            "omitted allowed_modes must fail deserialization"
        );

        // 3. Unknown mode identifier in allowed_modes is rejected by check().
        let unknown: AccountAiPreferences = serde_json::from_str(
            r#"{"ai_mode":"eu-sovereign","allowed_modes":["eu-sovereign","hyper-cloud"]}"#,
        )?;
        assert!(unknown.check().is_err());
        assert!(matches!(
            AiPolicyState::from_validated(unknown),
            AiPolicyState::Unavailable(_)
        ));

        // 4. Explicit Frontier lists are permitted.
        let explicit_all: AccountAiPreferences = serde_json::from_str(
            r#"{"ai_mode":"eu-hybrid","allowed_modes":["eu-sovereign","eu-hybrid","frontier"]}"#,
        )?;
        explicit_all.check()?;
        assert!(explicit_all.is_mode_allowed(AiPrivacyMode::EuSovereign));
        assert!(explicit_all.is_mode_allowed(AiPrivacyMode::EuHybrid));
        assert!(explicit_all.is_mode_allowed(AiPrivacyMode::Frontier));
        let loaded = AiPolicyState::from_validated(explicit_all);
        assert!(loaded.as_loaded().is_some());
        assert!(loaded.is_mode_allowed(AiPrivacyMode::Frontier));

        let frontier_only: AccountAiPreferences =
            serde_json::from_str(r#"{"ai_mode":"frontier","allowed_modes":["frontier"]}"#)?;
        frontier_only.check()?;
        assert!(!frontier_only.is_mode_allowed(AiPrivacyMode::EuSovereign));
        assert!(!frontier_only.is_mode_allowed(AiPrivacyMode::EuHybrid));
        assert!(frontier_only.is_mode_allowed(AiPrivacyMode::Frontier));

        // 5. Loading and Unavailable states fail closed for every mode.
        let loading = AiPolicyState::Loading;
        let unavailable = AiPolicyState::Unavailable("Hub unreachable".into());
        for mode in [
            AiPrivacyMode::EuSovereign,
            AiPrivacyMode::EuHybrid,
            AiPrivacyMode::Frontier,
        ] {
            assert!(!loading.is_mode_allowed(mode));
            assert!(!unavailable.is_mode_allowed(mode));
        }
        assert_eq!(unavailable.unavailable_reason(), Some("Hub unreachable"));

        // 6. Wire fetch rejects omitted and empty allowed_modes replies.
        let (base, handle) = fixture_server(vec![
            http_reply("200 OK", "application/json", r#"{"ai_mode":"eu-hybrid"}"#),
            http_reply(
                "200 OK",
                "application/json",
                r#"{"ai_mode":"eu-hybrid","allowed_modes":[]}"#,
            ),
            http_reply(
                "200 OK",
                "application/json",
                r#"{"ai_mode":"eu-sovereign","allowed_modes":["eu-sovereign","bogus"]}"#,
            ),
        ])?;
        let tok =
            Secret::new("ssp_pol_test").ok_or_else(|| Error::Config("missing token".into()))?;
        assert!(fetch_ai_preferences(&base, &tok, Silence::default()).is_err());
        assert!(fetch_ai_preferences(&base, &tok, Silence::default()).is_err());
        assert!(fetch_ai_preferences(&base, &tok, Silence::default()).is_err());
        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn alpha3_gate_requires_allowed_and_positive_balance() {
        let funded = AccountAi {
            balance_neur: 2_500_000_000,
            available_neur: 2_500_000_000,
            allowed: true,
            ..AccountAi::default()
        };
        assert!(is_alpha3_enabled(&funded));

        let empty = AccountAi {
            balance_neur: 0,
            available_neur: 0,
            allowed: true,
            ..AccountAi::default()
        };
        assert!(!is_alpha3_enabled(&empty));

        let disallowed = AccountAi {
            balance_neur: 5_000_000_000,
            available_neur: 5_000_000_000,
            allowed: false,
            ..AccountAi::default()
        };
        assert!(!is_alpha3_enabled(&disallowed));
    }

    #[test]
    fn fetches_account_ai_from_fixture_registry() -> Result<()> {
        let body = serde_json::to_string(&AccountAi {
            balance_neur: 4_820_000_000,
            available_neur: 4_820_000_000,
            month_neur: 180_000_000,
            month_start: 1_764_547_200,
            allowed: true,
            ..AccountAi::default()
        })?;
        let (base, handle) = fixture_server(vec![http_reply("200 OK", "application/json", &body)])?;
        let tok = Secret::new("ssp_fixture_token")
            .ok_or_else(|| Error::Config("missing token".into()))?;
        let ai = fetch_account_ai(&base, &tok, Silence::default())?;
        assert_eq!(format_eur(ai.balance_neur), "€4.82");
        assert_eq!(format_eur(ai.month_neur), "€0.18");
        assert!(is_alpha3_enabled(&ai));
        let seen = handle.join().unwrap_or_default();
        assert_eq!(seen.len(), 1);
        let req = seen[0].to_ascii_lowercase();
        assert!(req.starts_with("get /v1/account/ai "), "{req}");
        assert!(
            req.contains("authorization: bearer ssp_fixture_token"),
            "{req}"
        );
        Ok(())
    }

    #[test]
    fn fixture_relay_streams_and_completes_with_account_token() -> Result<()> {
        let sse = concat!(
            "data: {\"id\":\"c1\",\"model\":\"zai-org/GLM-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Checking board. \"}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"zai-org/GLM-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"act\",\"arguments\":\"{\\\"verb\\\":\\\"project.issues\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"zai-org/GLM-5.3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"zai-org/GLM-5.3\",\"choices\":[],\"usage\":{\"prompt_tokens\":600,\"prompt_tokens_details\":{\"cached_tokens\":450},\"completion_tokens\":30}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base, handle) = fixture_server(vec![http_reply("200 OK", "text/event-stream", sse)])?;
        let profile = ModelProfile::sparksmith_account("");
        let endpoint = Endpoint::parse(&base)?;
        let token = Secret::new("ssp_live_test_token");
        let mut backend = connect_with_key(&profile, &endpoint, token)?;

        let messages = [Message {
            role: Role::User,
            content: vec![Part::text("Check issues")],
        }];
        let tools = [ToolSpec {
            name: "act".into(),
            description: "Run a Sparksmith verb".into(),
            input_schema: json!({"type": "object"}),
        }];
        let mut streamed_text = String::new();
        let cancel = AtomicBool::new(false);
        let reply = backend.stream(
            &ModelRequest {
                system: "You are Sparksmith.",
                tools: &tools,
                messages: &messages,
                max_output_tokens: 1024,
                timeout: None,
                reasoning: None,
                phase: Some("repair"),
                ai_mode: Some("eu-sovereign"),
                hub_project: Some("acme/sensor"),
            },
            &mut |delta| {
                if let crate::model::Delta::Text(t) = delta {
                    streamed_text.push_str(&t);
                }
            },
            &cancel,
        )?;

        assert_eq!(reply.stop, StopReason::ToolCalls);
        assert_eq!(streamed_text, "Checking board. ");
        assert_eq!(reply.usage.cache_read_tokens, 450);
        assert_eq!(reply.usage.output_tokens, 30);

        let seen = handle.join().unwrap_or_default();
        let req = seen[0].to_ascii_lowercase();
        assert!(
            req.contains("authorization: bearer ssp_live_test_token"),
            "{req}"
        );
        assert!(req.contains("x-sparksmith-phase: repair"), "{req}");
        assert!(req.contains("x-sparksmith-mode: eu-sovereign"), "{req}");
        assert!(req.contains("x-sparksmith-project: acme/sensor"), "{req}");
        assert!(
            req.contains("\"reasoning_effort\": \"low\"")
                || req.contains("\"reasoning_effort\":\"low\""),
            "{req}"
        );
        Ok(())
    }

    #[test]
    fn http_wire_captures_relay_telemetry_headers_on_post_and_stream() -> Result<()> {
        let json_body = r#"{"model":"auto","choices":[{"message":{"role":"assistant","content":"Done."},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":4}}"#;
        let post_reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-sparksmith-mode: eu-sovereign\r\nx-sparksmith-phase: floorplan\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json_body}",
            json_body.len()
        );
        let sse_body = concat!(
            "data: {\"model\":\"auto\",\"choices\":[{\"delta\":{\"content\":\"Streamed.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let stream_reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-sparksmith-mode: eu-hybrid\r\nx-sparksmith-phase: routing\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_body}",
            sse_body.len()
        );
        let (base, handle) = fixture_server(vec![post_reply, stream_reply])?;
        let profile = ModelProfile::sparksmith_account("");
        let endpoint = Endpoint::parse(&base)?;
        let mut backend = connect_with_key(&profile, &endpoint, Secret::new("ssp_hdr_test"))?;
        let messages = [Message {
            role: Role::User,
            content: vec![Part::text("Plan")],
        }];
        let req = ModelRequest {
            system: "sys",
            tools: &[],
            messages: &messages,
            max_output_tokens: 64,
            timeout: None,
            reasoning: None,
            phase: Some("floorplan"),
            ai_mode: Some("eu-sovereign"),
            hub_project: None,
        };
        let post_out = backend.send(&req)?;
        let meta = post_out
            .relay_meta
            .ok_or_else(|| Error::Protocol("missing POST relay_meta".into()))?;
        assert_eq!(meta.mode.as_deref(), Some("eu-sovereign"));
        assert_eq!(meta.phase.as_deref(), Some("floorplan"));

        let cancel = AtomicBool::new(false);
        let stream_out = backend.stream(&req, &mut |_| {}, &cancel)?;
        let smeta = stream_out
            .relay_meta
            .ok_or_else(|| Error::Protocol("missing stream relay_meta".into()))?;
        assert_eq!(smeta.mode.as_deref(), Some("eu-hybrid"));
        assert_eq!(smeta.phase.as_deref(), Some("routing"));
        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn ai_preferences_routes_round_trip() -> Result<()> {
        let get_body =
            r#"{"ai_mode":"eu-sovereign","allowed_modes":["eu-sovereign","eu-hybrid","frontier"]}"#;
        let put_body =
            r#"{"ai_mode":"frontier","allowed_modes":["eu-sovereign","eu-hybrid","frontier"]}"#;
        let proj_body = r#"{"project_ai_mode":"eu-sovereign","effective_ai_mode":"eu-sovereign","locked_sovereign":true,"can_edit":false}"#;
        let (base, handle) = fixture_server(vec![
            http_reply("200 OK", "application/json", get_body),
            http_reply("200 OK", "application/json", put_body),
            http_reply("200 OK", "application/json", proj_body),
        ])?;
        let tok =
            Secret::new("ssp_pref_test").ok_or_else(|| Error::Config("missing token".into()))?;
        let pref = fetch_ai_preferences(&base, &tok, Silence::default())?;
        assert_eq!(pref.ai_mode, AiPrivacyMode::EuSovereign);
        let updated =
            update_ai_preferences(&base, &tok, AiPrivacyMode::Frontier, Silence::default())?;
        assert_eq!(updated.ai_mode, AiPrivacyMode::Frontier);
        let proj = fetch_project_ai_preferences(&base, &tok, "acme", "board", Silence::default())?;
        assert!(proj.locked_sovereign);
        assert_eq!(proj.effective_ai_mode, AiPrivacyMode::EuSovereign);
        let seen = handle.join().unwrap_or_default();
        assert_eq!(seen.len(), 3);
        assert!(
            seen[0]
                .to_ascii_lowercase()
                .starts_with("get /v1/account/ai/preferences ")
        );
        assert!(
            seen[1]
                .to_ascii_lowercase()
                .starts_with("put /v1/account/ai/preferences ")
        );
        let put_body_sent = seen[1]
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.trim())
            .unwrap_or_default();
        let put_json_val: serde_json::Value = serde_json::from_str(put_body_sent)?;
        assert_eq!(put_json_val, json!({"ai_mode": "frontier"}));
        let strict_put: sparksmith_hub_contract::ai::UpdateAccountAiPreferences =
            serde_json::from_str(put_body_sent)?;
        assert_eq!(
            strict_put.ai_mode,
            sparksmith_hub_contract::ai::AiPrivacyMode::Frontier
        );
        assert!(
            seen[2]
                .to_ascii_lowercase()
                .starts_with("get /v1/projects/acme/board/ai/preferences ")
        );
        Ok(())
    }

    #[test]
    fn http_402_preserves_server_message_instead_of_claiming_zero_balance() {
        let partial = explain_ai_error(
            402,
            Some(codes::AI_NO_CREDIT),
            "This request may cost more than the €0.18 you have free.",
        );
        let msg = partial.unwrap_or_default();
        assert!(
            msg.contains("This request may cost more than the €0.18 you have free."),
            "expected server message preserved, got {msg:?}"
        );
        assert!(
            !msg.contains("€0.00"),
            "must not falsely claim €0.00 balance when user has credit: {msg:?}"
        );

        let untyped_402 = explain_ai_error(402, None, "Hold requires €0.25; €0.10 free.");
        let untyped_msg = untyped_402.unwrap_or_default();
        assert!(
            untyped_msg.contains("Hold requires €0.25; €0.10 free."),
            "got {untyped_msg:?}"
        );
        assert!(!untyped_msg.contains("€0.00"), "got {untyped_msg:?}");

        let empty_402 = explain_ai_error(402, Some(codes::AI_NO_CREDIT), "");
        let empty_msg = empty_402.unwrap_or_default();
        assert!(
            empty_msg.contains("Not enough Sparksmith AI credit"),
            "got {empty_msg:?}"
        );
        assert!(!empty_msg.contains("€0.00"), "got {empty_msg:?}");
    }

    #[test]
    fn fixture_relay_maps_zero_credit_signed_out_plan_and_suspended_errors() -> Result<()> {
        let cases = [
            (
                "401 Unauthorized",
                r#"{"error":{"code":"ai.not_signed_in","message":"No token","type":"sparksmith_error"}}"#,
                401u16,
                "Sign in to your Sparksmith account",
            ),
            (
                "402 Payment Required",
                r#"{"error":{"code":"ai.no_credit","message":"This request may cost more than the €0.12 you have free.","type":"sparksmith_error"}}"#,
                402u16,
                "This request may cost more than the €0.12 you have free.",
            ),
            (
                "403 Forbidden",
                r#"{"error":{"code":"ai.plan","message":"No AI on plan","type":"sparksmith_error"}}"#,
                403u16,
                "plan does not include built-in AI",
            ),
            (
                "403 Forbidden",
                r#"{"error":{"code":"account.suspended","message":"abuse review","type":"sparksmith_error"}}"#,
                403u16,
                "suspended: abuse review",
            ),
        ];

        for (status_line, body, expected_status, expected_phrase) in cases {
            let (base, handle) =
                fixture_server(vec![http_reply(status_line, "application/json", body)])?;
            let profile = ModelProfile::sparksmith_account("");
            let endpoint = Endpoint::parse(&base)?;
            let mut backend = connect_with_key(&profile, &endpoint, Secret::new("ssp_err_test"))?;
            let messages = [Message {
                role: Role::User,
                content: vec![Part::text("hi")],
            }];
            let err = backend
                .send(&ModelRequest {
                    system: "sys",
                    tools: &[],
                    messages: &messages,
                    max_output_tokens: 64,
                    timeout: None,
                    reasoning: None,
                    phase: None,
                    ai_mode: None,
                    hub_project: None,
                })
                .err()
                .ok_or_else(|| Error::Protocol("expected refusal".into()))?;
            match err {
                Error::Api { status, message } => {
                    assert_eq!(status, expected_status);
                    assert!(
                        message.contains(expected_phrase),
                        "expected {expected_phrase:?} in {message:?}"
                    );
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "expected Error::Api, got {other:?}"
                    )));
                }
            }
            let _ = handle.join();
        }
        Ok(())
    }
}
