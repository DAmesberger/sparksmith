//! In-app feedback report helpers: deterministic secret redaction + bounding
//! for AI chat logs and context-aware attachment recommendations.
//!
//! Privacy invariants:
//! - Never allows raw API keys, bearer tokens, or auth headers to survive into
//!   serialized chat logs.
//! - Hard-disables all attachment recommendations and auto-checked screenshots
//!   whenever Hub NDA lock (`locked_sovereign`) is active.
//! - Reuses [`crate::reproducer::check_reproducer_upload_allowed`] to gate
//!   anonymized board geometry recommendations.
#![forbid(unsafe_code)]

use crate::reproducer::check_reproducer_upload_allowed;
use serde_json::{Map, Value, json};
use sparksmith_hub_contract::ai::AiPrivacyMode;
use sparksmith_hub_contract::feedback::FeedbackEntryPoint;
use sparksmith_hub_contract::limits::MAX_FEEDBACK_CHAT_LOG_BYTES;

const TRUNCATED_MARKER: &str = "[truncated]";
const REDACTED_MARKER: &str = "[REDACTED]";
const REDACTED_KEY_MARKER: &str = "[REDACTED_API_KEY]";

/// Lightweight signals extracted from an AI chat turn to guide opt-in
/// attachment recommendations without leaking design data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatTurnSignals {
    pub tool_names: Vec<String>,
    pub tool_error_count: usize,
    pub has_visual_card: bool,
    pub has_placement_card: bool,
    pub has_repair_card: bool,
    pub open_nets: usize,
    pub drc_errors: usize,
    pub erc_errors: usize,
}

/// Deterministic context-aware attachment recommendations shown in the
/// desktop feedback modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachmentRecommendations {
    pub recommend_screenshot: Option<String>,
    pub recommend_chat_log: Option<String>,
    pub recommend_repro: Option<String>,
    pub auto_check_screenshot: bool,
    pub nda_locked: bool,
}

impl AttachmentRecommendations {
    /// True when at least one optional attachment is recommended.
    pub fn any(&self) -> bool {
        self.recommend_screenshot.is_some()
            || self.recommend_chat_log.is_some()
            || self.recommend_repro.is_some()
    }

    /// Collect non-empty recommendation reasons in display order.
    pub fn reasons(&self) -> Vec<&str> {
        [
            self.recommend_chat_log.as_deref(),
            self.recommend_screenshot.as_deref(),
            self.recommend_repro.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

const VISUAL_TOOL_HINTS: &[&str] = &[
    "render",
    "place",
    "autoroute",
    "floorplan",
    "generator",
    "preview",
    "visual",
    "screenshot",
    "snapshot",
    "3d",
];

const ROUTING_TOOL_HINTS: &[&str] = &[
    "pcb.autoroute",
    "layout.autoroute",
    "pcb.place",
    "layout.place",
    "plan.place",
    "pcb.fill",
    "layout.fill",
    "plan.suggest",
    "plan.decide",
    "autoroute",
];

const VISUAL_KEYWORDS: &[&str] = &[
    "overlap",
    "clipped",
    "clipping",
    "blank",
    "glitch",
    "ugly",
    "button",
    "dialog",
    "modal",
    "scroll",
    "render",
    "3d",
    "layout",
    "panel",
    "toolbar",
    "blurry",
    "flicker",
    "misaligned",
    "screenshot",
    "ui",
];

const ROUTING_KEYWORDS: &[&str] = &[
    "trace",
    "detour",
    "via",
    "placement",
    "autoroute",
    "routing",
    "drc",
    "clearance",
    "open net",
    "unrouted",
    "pour",
    "copper fill",
    "diff pair",
];

fn contains_keyword(haystack_lower: &str, keywords: &[&'static str]) -> Option<&'static str> {
    keywords.iter().copied().find(|kw| {
        if kw.len() <= 2 {
            // Avoid false positives like "ui" inside "build" or "3d" inside random hashes.
            haystack_lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == *kw)
        } else {
            haystack_lower.contains(kw)
        }
    })
}

fn matching_tool<'a>(signals: &'a ChatTurnSignals, hints: &[&str]) -> Option<&'a str> {
    signals.tool_names.iter().map(String::as_str).find(|name| {
        let lower = name.to_ascii_lowercase();
        hints.iter().any(|h| lower.contains(h))
    })
}

/// Recommend opt-in attachments based on entry point, AI turn signals, live
/// title/description text, and sovereign/NDA privacy locks.
pub fn recommend_attachments(
    entry_point: FeedbackEntryPoint,
    signals: Option<&ChatTurnSignals>,
    title: &str,
    description: &str,
    has_chat_history: bool,
    privacy_mode: AiPrivacyMode,
    locked_sovereign: bool,
) -> AttachmentRecommendations {
    if locked_sovereign {
        return AttachmentRecommendations {
            recommend_screenshot: None,
            recommend_chat_log: None,
            recommend_repro: None,
            auto_check_screenshot: false,
            nda_locked: true,
        };
    }

    let auto_check_screenshot = matches!(
        entry_point,
        FeedbackEntryPoint::HelpMenu | FeedbackEntryPoint::Shortcut | FeedbackEntryPoint::StatusBar
    );

    let combined_lower = format!(
        "{} {}",
        title.to_ascii_lowercase(),
        description.to_ascii_lowercase()
    );
    let visual_kw = contains_keyword(&combined_lower, VISUAL_KEYWORDS);
    let routing_kw = contains_keyword(&combined_lower, ROUTING_KEYWORDS);

    let is_chat_entry = matches!(
        entry_point,
        FeedbackEntryPoint::AiChatTurn | FeedbackEntryPoint::AiChatHeader
    );

    if !is_chat_entry {
        let recommend_screenshot = if !auto_check_screenshot {
            Some(
                visual_kw
                    .map(|kw| {
                        format!(
                            "Mentioned \"{kw}\" — an annotated screenshot helps reproduce UI issues."
                        )
                    })
                    .unwrap_or_else(|| {
                        "An annotated screenshot helps pinpoint UI or visual issues.".to_owned()
                    }),
            )
        } else {
            None
        };
        let recommend_repro = if routing_kw.is_some()
            && check_reproducer_upload_allowed(privacy_mode, locked_sovereign).is_ok()
        {
            Some(
                "Routing or DRC issue detected — anonymized board geometry helps reproduce it."
                    .to_owned(),
            )
        } else {
            None
        };
        return AttachmentRecommendations {
            recommend_screenshot,
            recommend_chat_log: None,
            recommend_repro,
            auto_check_screenshot,
            nda_locked: false,
        };
    }

    // AI Chat entry points never auto-check screenshot; instead they explain
    // exactly which attachments would help.
    let recommend_chat_log = if has_chat_history {
        let reason = match signals {
            Some(s) if s.tool_error_count > 0 && !s.tool_names.is_empty() => format!(
                "This turn ran {} tool call(s) with {} error(s) — attaching the redacted AI chat log shows what happened.",
                s.tool_names.len(),
                s.tool_error_count
            ),
            Some(s) if !s.tool_names.is_empty() => format!(
                "This turn ran {} tool call(s) — attaching the redacted AI chat log helps reproduce the assistant's steps.",
                s.tool_names.len()
            ),
            _ => {
                "Attaching the redacted AI chat & tool log helps us reproduce this turn.".to_owned()
            }
        };
        Some(reason)
    } else {
        None
    };

    let recommend_screenshot = if let Some(s) = signals {
        if s.has_visual_card {
            Some(
                "This turn produced a visual critique card — an annotated screenshot captures what you see."
                    .to_owned(),
            )
        } else if s.has_placement_card {
            Some(
                "This turn produced a placement picker — an annotated screenshot shows the layout result."
                    .to_owned(),
            )
        } else if let Some(tool) = matching_tool(s, VISUAL_TOOL_HINTS) {
            Some(format!(
                "This turn used `{tool}` — an annotated screenshot captures the rendered result."
            ))
        } else {
            visual_kw.map(|kw| {
                format!(
                    "Your report mentions \"{kw}\" — an annotated screenshot helps pinpoint the visual issue."
                )
            })
        }
    } else {
        visual_kw.map(|kw| {
            format!(
                "Your report mentions \"{kw}\" — an annotated screenshot helps pinpoint the visual issue."
            )
        })
    };

    let repro_allowed = check_reproducer_upload_allowed(privacy_mode, locked_sovereign).is_ok();
    let recommend_repro = if repro_allowed {
        if let Some(s) = signals {
            if let Some(tool) = matching_tool(s, ROUTING_TOOL_HINTS) {
                Some(format!(
                    "This turn ran `{tool}` — anonymized board geometry (no net or part names) helps reproduce it."
                ))
            } else if s.has_repair_card || s.open_nets > 0 || s.drc_errors > 0 {
                let detail = if s.open_nets > 0 && s.drc_errors > 0 {
                    format!(
                        "{} open net(s) and {} DRC error(s)",
                        s.open_nets, s.drc_errors
                    )
                } else if s.open_nets > 0 {
                    format!("{} open net(s)", s.open_nets)
                } else if s.drc_errors > 0 {
                    format!("{} DRC error(s)", s.drc_errors)
                } else {
                    "an autoroute repair card".to_owned()
                };
                Some(format!(
                    "This turn reported {detail} — anonymized board geometry helps reproduce the routing problem."
                ))
            } else {
                routing_kw.map(|kw| {
                    format!(
                        "Your report mentions \"{kw}\" — anonymized board geometry helps reproduce routing/DRC issues."
                    )
                })
            }
        } else {
            routing_kw.map(|kw| {
                format!(
                    "Your report mentions \"{kw}\" — anonymized board geometry helps reproduce routing/DRC issues."
                )
            })
        }
    } else {
        None
    };

    AttachmentRecommendations {
        recommend_screenshot,
        recommend_chat_log,
        recommend_repro,
        auto_check_screenshot: false,
        nda_locked: false,
    }
}

/// Deterministically scrub API keys, bearer tokens, GitHub tokens, and
/// sensitive header/env values from free-form text.
pub fn scrub_secrets(input: &str) -> String {
    let mut text = input.to_owned();
    text = scrub_prefixed_tokens(&text, "sk-ant-", 8, REDACTED_KEY_MARKER);
    text = scrub_prefixed_tokens(&text, "sk-", 12, REDACTED_KEY_MARKER);
    text = scrub_prefixed_tokens(&text, "ghp_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "gho_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghu_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghs_", 12, REDACTED_MARKER);
    text = scrub_prefixed_tokens(&text, "ghr_", 12, REDACTED_MARKER);
    text = scrub_bearer(&text);
    for key in ["x-api-key", "authorization", "sparksmith_token"] {
        text = scrub_named_secret(&text, key);
    }
    text
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn scrub_prefixed_tokens(input: &str, prefix: &str, min_tail: usize, replacement: &str) -> String {
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_token_char(bytes[i - 1]);
        if boundary_ok && bytes[i..].starts_with(pbytes) {
            let mut end = i + pbytes.len();
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            if end - (i + pbytes.len()) >= min_tail {
                out.push_str(replacement);
                i = end;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let needle = b"bearer ";
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_ok && lbytes[i..].starts_with(needle) {
            let mut val_start = i + needle.len();
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            let mut end = val_start;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'"' | b'\'' | b',' | b'}' | b']' | b')' | b';')
            {
                end += 1;
            }
            if end > val_start {
                out.push_str(&input[i..val_start]);
                out.push_str(REDACTED_MARKER);
                i = end;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_named_secret(input: &str, key_lower: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let kbytes = key_lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_token_char(bytes[i - 1]);
        if boundary_ok && lbytes[i..].starts_with(kbytes) {
            let after_key = i + kbytes.len();
            let mut p = after_key;
            // Allow closing quote for JSON keys like `"x-api-key": "..."`.
            if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
                p += 1;
            }
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < bytes.len() && matches!(bytes[p], b':' | b'=') {
                p += 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                let quote = if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
                    let q = bytes[p];
                    p += 1;
                    Some(q)
                } else {
                    None
                };
                let val_start = p;
                let mut end = val_start;
                if let Some(q) = quote {
                    while end < bytes.len() && bytes[end] != q && bytes[end] != b'\n' {
                        end += 1;
                    }
                } else {
                    while end < bytes.len()
                        && !matches!(
                            bytes[end],
                            b'\r' | b'\n' | b',' | b'}' | b']' | b';' | b'"' | b'\''
                        )
                    {
                        end += 1;
                    }
                }
                if end > val_start {
                    out.push_str(&input[i..val_start]);
                    out.push_str(REDACTED_MARKER);
                    i = end;
                    continue;
                }
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "x-api-key"
            | "x_api_key"
            | "api_key"
            | "apikey"
            | "sparksmith_token"
            | "access_token"
            | "refresh_token"
            | "bearer_token"
    )
}

fn scrub_json_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(scrub_secrets(s)),
        Value::Array(items) => Value::Array(items.iter().map(scrub_json_value).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_json_key(k) {
                    out.insert(k.clone(), Value::String(REDACTED_MARKER.to_owned()));
                } else {
                    out.insert(k.clone(), scrub_json_value(v));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn truncate_str_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let keep = max_bytes.saturating_sub(TRUNCATED_MARKER.len() + 1);
    let mut end = keep.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        TRUNCATED_MARKER.to_owned()
    } else {
        format!("{} {TRUNCATED_MARKER}", &s[..end])
    }
}

fn truncate_json_strings(value: &mut Value, max_str_bytes: usize) {
    match value {
        Value::String(s) => {
            if s.len() > max_str_bytes {
                *s = truncate_str_bytes(s, max_str_bytes);
            }
        }
        Value::Array(items) => {
            for item in items {
                truncate_json_strings(item, max_str_bytes);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                truncate_json_strings(v, max_str_bytes);
            }
        }
        _ => {}
    }
}

fn drop_oldest_entries(value: &mut Value) -> bool {
    let marker = json!({ "kind": "truncated", "note": TRUNCATED_MARKER });
    if let Value::Array(arr) = value {
        if arr.len() <= 1 {
            return false;
        }
        let drop_n = (arr.len() / 2).max(1);
        let mut tail = arr.split_off(drop_n);
        let mut next = Vec::with_capacity(tail.len() + 1);
        next.push(marker);
        next.append(&mut tail);
        *arr = next;
        return true;
    }
    if let Value::Object(map) = value {
        for key in ["items", "turns", "messages", "events"] {
            if let Some(Value::Array(arr)) = map.get_mut(key)
                && arr.len() > 2
            {
                let start = usize::from(
                    arr.first()
                        .and_then(|v| v.get("kind"))
                        .and_then(Value::as_str)
                        == Some("truncated"),
                );
                let removable = arr.len().saturating_sub(start);
                if removable <= 1 {
                    continue;
                }
                let drop_n = (removable / 2).max(1);
                let mut kept = arr.split_off(start + drop_n);
                let mut next = Vec::with_capacity(kept.len() + 1);
                next.push(marker);
                next.append(&mut kept);
                *arr = next;
                return true;
            }
        }
    }
    false
}

/// Scrub secrets and bound a serialized AI chat / tool log JSON value to
/// `<= MAX_FEEDBACK_CHAT_LOG_BYTES` (512 KiB), cleanly truncating oversized
/// tool outputs with `"[truncated]"` before falling back to dropping the
/// oldest log items.
pub fn redact_chat_log_json(log: &Value) -> String {
    redact_chat_log_json_with_limit(log, MAX_FEEDBACK_CHAT_LOG_BYTES)
}

/// Internal testable entry point allowing a custom byte budget.
pub fn redact_chat_log_json_with_limit(log: &Value, max_bytes: usize) -> String {
    let mut scrubbed = scrub_json_value(log);
    if let Ok(encoded) = serde_json::to_string(&scrubbed)
        && encoded.len() <= max_bytes
    {
        return encoded;
    }

    // Pass 1: progressively bound oversized tool outputs & text blobs.
    for cap in [8_192usize, 2_048, 512, 160] {
        truncate_json_strings(&mut scrubbed, cap);
        if let Ok(encoded) = serde_json::to_string(&scrubbed)
            && encoded.len() <= max_bytes
        {
            return encoded;
        }
    }

    // Pass 2: drop oldest entries from top-level or known log arrays.
    for _ in 0..32 {
        if !drop_oldest_entries(&mut scrubbed) {
            break;
        }
        if let Ok(encoded) = serde_json::to_string(&scrubbed)
            && encoded.len() <= max_bytes
        {
            return encoded;
        }
    }

    // Guaranteed bounded valid JSON fallback.
    let fallback = json!({
        "truncated": true,
        "note": TRUNCATED_MARKER,
    });
    let s = serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_owned());
    if s.len() <= max_bytes {
        s
    } else {
        "{}".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_secrets_removes_api_keys_bearer_github_and_env_tokens() {
        let raw = concat!(
            "Anthropic key sk-ant-api03-ABCDEF1234567890_secret\n",
            "OpenAI key sk-proj-9876543210abcdefghij\n",
            "Header Authorization: Bearer tok_live_supersecret_999\n",
            "x-api-key: my-secret-header-value\n",
            "SPARKSMITH_TOKEN=ss_tok_secret_value\n",
            "GitHub ghp_0123456789abcdefABCDEF and gho_abcdef0123456789\n",
        );
        let clean = scrub_secrets(raw);
        assert!(!clean.contains("ABCDEF1234567890"), "{clean}");
        assert!(!clean.contains("9876543210abcdefghij"), "{clean}");
        assert!(!clean.contains("tok_live_supersecret_999"), "{clean}");
        assert!(!clean.contains("my-secret-header-value"), "{clean}");
        assert!(!clean.contains("ss_tok_secret_value"), "{clean}");
        assert!(!clean.contains("ghp_0123456789"), "{clean}");
        assert!(!clean.contains("gho_abcdef0123456789"), "{clean}");
        assert!(clean.contains(REDACTED_KEY_MARKER), "{clean}");
        assert!(clean.contains(REDACTED_MARKER), "{clean}");
    }

    #[test]
    fn redact_chat_log_json_scrubs_sensitive_keys_and_truncates_within_limit() {
        let huge = "A".repeat(12_000);
        let payload = json!({
            "turn_id": 7,
            "headers": {
                "Authorization": "Bearer secret-jwt-token",
                "x-api-key": "sk-ant-1234567890abcdef"
            },
            "items": [
                { "kind": "you", "text": "Route the board with token SPARKSMITH_TOKEN=topsecret" },
                { "kind": "call", "name": "layout.autoroute", "reply": huge },
                { "kind": "reply", "text": "Done with sk-proj-abcdefghijklmnop" }
            ]
        });
        let out = redact_chat_log_json_with_limit(&payload, 2_048);
        assert!(out.len() <= 2_048, "len={} exceeded 2048", out.len());
        assert!(!out.contains("secret-jwt-token"));
        assert!(!out.contains("sk-ant-1234567890"));
        assert!(!out.contains("topsecret"));
        assert!(!out.contains("sk-proj-abcdefghijklmnop"));
        assert!(out.contains(TRUNCATED_MARKER), "{out}");
        let parsed: Value = serde_json::from_str(&out).unwrap_or_default();
        assert_eq!(parsed["headers"]["Authorization"], REDACTED_MARKER);
        assert_eq!(parsed["headers"]["x-api-key"], REDACTED_MARKER);
    }

    #[test]
    fn recommend_attachments_matrix_respects_entry_points_signals_and_nda_lock() {
        // 1. HelpMenu auto-checks screenshot when unlocked.
        let help = recommend_attachments(
            FeedbackEntryPoint::HelpMenu,
            None,
            "Button clipped",
            "Close button overlaps title",
            false,
            AiPrivacyMode::EuHybrid,
            false,
        );
        assert!(help.auto_check_screenshot);
        assert!(!help.nda_locked);

        // 2. Shortcut and StatusBar also auto-check screenshot.
        assert!(
            recommend_attachments(
                FeedbackEntryPoint::Shortcut,
                None,
                "",
                "",
                false,
                AiPrivacyMode::Frontier,
                false,
            )
            .auto_check_screenshot
        );
        assert!(
            recommend_attachments(
                FeedbackEntryPoint::StatusBar,
                None,
                "",
                "",
                false,
                AiPrivacyMode::EuSovereign,
                false,
            )
            .auto_check_screenshot
        );

        // 3. NDA lock (locked_sovereign) disables ALL recommendations and auto-check.
        let nda_signals = ChatTurnSignals {
            tool_names: vec!["pcb.autoroute".into(), "render_pcb".into()],
            tool_error_count: 2,
            has_visual_card: true,
            has_placement_card: true,
            has_repair_card: true,
            open_nets: 4,
            drc_errors: 3,
            erc_errors: 1,
        };
        let locked = recommend_attachments(
            FeedbackEntryPoint::HelpMenu,
            Some(&nda_signals),
            "overlap trace autoroute",
            "drc error",
            true,
            AiPrivacyMode::EuHybrid,
            true,
        );
        assert!(locked.nda_locked);
        assert!(!locked.auto_check_screenshot);
        assert!(locked.recommend_screenshot.is_none());
        assert!(locked.recommend_chat_log.is_none());
        assert!(locked.recommend_repro.is_none());

        // 4. AI Chat turn with autoroute + errors: no auto-check screenshot, recommends chat + screenshot + repro.
        let chat_route = recommend_attachments(
            FeedbackEntryPoint::AiChatTurn,
            Some(&ChatTurnSignals {
                tool_names: vec!["pcb.autoroute".into()],
                tool_error_count: 2,
                has_repair_card: true,
                open_nets: 3,
                ..Default::default()
            }),
            "Failed to route SPI",
            "Left open nets",
            true,
            AiPrivacyMode::EuHybrid,
            false,
        );
        assert!(!chat_route.auto_check_screenshot);
        assert!(
            chat_route
                .recommend_chat_log
                .as_deref()
                .is_some_and(|r| r.contains("2 error"))
        );
        assert!(chat_route.recommend_screenshot.is_some());
        assert!(chat_route.recommend_repro.is_some());

        // 5. Same AI Chat turn under EuSovereign privacy mode: repro is NOT recommended!
        let chat_sovereign = recommend_attachments(
            FeedbackEntryPoint::AiChatTurn,
            Some(&ChatTurnSignals {
                tool_names: vec!["pcb.autoroute".into()],
                tool_error_count: 1,
                open_nets: 2,
                ..Default::default()
            }),
            "",
            "",
            true,
            AiPrivacyMode::EuSovereign,
            false,
        );
        assert!(!chat_sovereign.auto_check_screenshot);
        assert!(chat_sovereign.recommend_chat_log.is_some());
        assert!(chat_sovereign.recommend_repro.is_none());

        // 6. Plain text AI chat turn (no visual/routing tools, no visual/routing keywords):
        // recommends chat log ONLY, NOT screenshot or repro.
        let chat_text_only = recommend_attachments(
            FeedbackEntryPoint::AiChatHeader,
            Some(&ChatTurnSignals {
                tool_names: vec!["find".into(), "describe".into()],
                ..Default::default()
            }),
            "Wrong resistor calculation",
            "The explanation used 1k instead of 10k.",
            true,
            AiPrivacyMode::Frontier,
            false,
        );
        assert!(!chat_text_only.auto_check_screenshot);
        assert!(chat_text_only.recommend_chat_log.is_some());
        assert!(chat_text_only.recommend_screenshot.is_none());
        assert!(chat_text_only.recommend_repro.is_none());
    }
}
