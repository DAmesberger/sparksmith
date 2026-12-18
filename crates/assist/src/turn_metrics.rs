//! Opt-in post-turn client timing & diagnostics telemetry
//! (`POST /v1/telemetry/turn-metrics`, contract 1.9).
//!
//! Privacy & transport invariants:
//! - Strictly gated by [`can_send_turn_metrics`]: ONLY sent when using
//!   `Provider::SparksmithAccount`, opt-in `extended_telemetry` is ON, and
//!   no Hub NDA / `locked_sovereign` lock is active.
//! - Matches `sparksmith-ai/src/routes/ext_telemetry.rs::verify_telemetry_caller`
//!   and `chat.rs` 100%: non-NDA-locked `eu-sovereign` harness/user runs are
//!   permitted when opted in, while `locked_sovereign` always fails closed.
//! - Sent to `SPARKSMITH_AI_URL` (`ai.sparksmith.io/v1/telemetry/turn-metrics`)
//!   over HTTPS or loopback (`http://127.0.0.1:<port>` for local harness),
//!   never over plain HTTP to another host and never to BYOK/local providers.
//! - [`TurnMetrics::check`] validates every string token before sending so no
//!   free text, PII, or prompt content can ever enter the payload.
use crate::http::{Agents, Next, Silence};
use crate::model::keys::Secret;
use crate::model::{AiPrivacyMode, Endpoint, Provider};
use crate::subagent::{AgentDecision, Isolation};
use crate::{Error, Result};
use sparksmith_core::ids::Id;
use sparksmith_core::layout::{CheckSettings, placed_pads};
use sparksmith_core::model::Project;
use sparksmith_hub_contract::limits::MAX_REPRO_DIAGNOSTIC_CODES;
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::status::ErrorBody;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::time::Duration;

pub use sparksmith_hub_contract::sparkroute_repro::TurnMetrics;

/// Best-effort silence timeout for background post-turn telemetry pings.
pub const DEFAULT_TURN_METRICS_TIMEOUT: Duration = Duration::from_secs(10);

/// Pure policy gate for opt-in post-turn client timing pings
/// (`POST /v1/telemetry/turn-metrics`, contract 1.9).
///
/// Mirrors server-side `sparksmith-ai/src/routes/ext_telemetry.rs`:
/// - Never fires for BYOK (`Anthropic`, `OpenAiCompatible`) or local endpoints.
/// - Never fires unless `extended_telemetry` is explicitly opted IN.
/// - Never fires when Hub NDA lock (`locked_sovereign`) is active.
/// - Permitted under unlocked `EuSovereign`, `EuHybrid`, and `Frontier`
///   because [`TurnMetrics`] carries only numeric timings, counts, and
///   whitelisted machine codes (zero PII, zero prompt text, zero board geometry).
pub fn can_send_turn_metrics(
    provider: Provider,
    extended_telemetry: bool,
    locked_sovereign: bool,
    _ai_mode: AiPrivacyMode,
) -> bool {
    provider == Provider::SparksmithAccount && extended_telemetry && !locked_sovereign
}

/// Resolve the full `POST /v1/telemetry/turn-metrics` URL from `ai_url`,
/// honoring `SPARKSMITH_AI_URL` when `ai_url` is blank, stripping any trailing
/// `/v1` segment so [`Route::TelemetryTurnMetrics`] never doubles `/v1`, and
/// enforcing HTTPS-or-loopback via [`Endpoint::check_key_allowed`].
pub fn resolve_turn_metrics_url(ai_url: &str) -> Result<(Endpoint, String)> {
    let raw = if ai_url.trim().is_empty() {
        crate::model::account::relay_base_url("")
    } else {
        ai_url.trim().trim_end_matches('/').to_owned()
    };
    let endpoint = Endpoint::parse(&raw)?;
    endpoint.check_key_allowed()?;
    let origin = endpoint
        .base()
        .strip_suffix("/v1")
        .unwrap_or(endpoint.base());
    let url = format!("{origin}{}", Route::TelemetryTurnMetrics.path());
    Ok((endpoint, url))
}

/// Send validated [`TurnMetrics`] to `POST {ai_url}/v1/telemetry/turn-metrics`.
///
/// Validates [`TurnMetrics::check`] before serializing or opening any socket.
pub fn post_turn_metrics(
    ai_url: &str,
    token: &Secret,
    metrics: &TurnMetrics,
    silence: Silence,
) -> Result<()> {
    post_turn_metrics_with_project(ai_url, token, None, metrics, silence)
}

/// Like [`post_turn_metrics`], also forwarding `X-Sparksmith-Project` when the
/// open board is linked to a Hub project so `sparksmith-ai` can enforce
/// project-level `locked_sovereign` NDA rules fail-closed.
pub fn post_turn_metrics_with_project(
    ai_url: &str,
    token: &Secret,
    hub_project: Option<&str>,
    metrics: &TurnMetrics,
    silence: Silence,
) -> Result<()> {
    metrics
        .check()
        .map_err(|e| Error::Config(format!("invalid turn metrics: {e}")))?;
    let (endpoint, url) = resolve_turn_metrics_url(ai_url)?;
    let body = serde_json::to_vec(metrics)?;
    let max_req = Route::TelemetryTurnMetrics.max_request();
    if max_req > 0 && (body.len() as u64) > max_req {
        return Err(Error::Config(format!(
            "turn-metrics body ({} bytes) exceeds limit ({max_req} bytes)",
            body.len()
        )));
    }
    let agents = Agents::new(endpoint.is_loopback());
    let bearer = format!("Bearer {}", token.expose());
    let token_clean = token.clone();
    let project_header = hub_project
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let max_reply = Route::TelemetryTurnMetrics.max_reply();
    let running = agents
        .start(move |agent, said| {
            let reply = send_once(
                agent,
                &url,
                &bearer,
                &token_clean,
                project_header.as_deref(),
                &body,
                max_reply,
                silence,
            );
            let _ = said.send(reply);
        })
        .map_err(Error::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            res
        }
        Next::Cancelled => Err(Error::Http("turn-metrics ping was stopped".into())),
        Next::Gone => Err(Error::Http(
            "turn-metrics ping ended without a reply".into(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn send_once(
    agent: &ureq::Agent,
    url: &str,
    bearer: &str,
    token: &Secret,
    hub_project: Option<&str>,
    body: &[u8],
    max_reply: u64,
    silence: Silence,
) -> Result<()> {
    let after = silence.after;
    let mut req = agent
        .post(url)
        .config()
        .timeout_per_read(after)
        .timeout_per_write(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .header("authorization", bearer)
        .header("content-type", sparksmith_hub_contract::route::MEDIA_TYPE)
        .header("accept", sparksmith_hub_contract::route::MEDIA_TYPE);
    if let Some(project) = hub_project {
        req = req.header("x-sparksmith-project", project);
    }
    let mut response = req.send(body).map_err(|e| {
        if crate::http::silent(&e) {
            Error::Silent(silence.why("Sparksmith AI"))
        } else {
            Error::Http(token.redact(&e.to_string()))
        }
    })?;
    let status = response.status().as_u16();
    let mut raw = Vec::new();
    let mut reader = response
        .body_mut()
        .as_reader()
        .take(max_reply.saturating_add(1));
    reader.read_to_end(&mut raw).map_err(|e| {
        if crate::http::silent_io(&e) {
            Error::Silent(silence.why("Sparksmith AI"))
        } else {
            Error::Http(token.redact(&e.to_string()))
        }
    })?;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let message = serde_json::from_slice::<ErrorBody>(&raw)
        .ok()
        .and_then(|err| err.error.message)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(&raw).trim().to_owned();
            if text.is_empty() {
                format!("HTTP {status}")
            } else {
                text
            }
        });
    Err(Error::Api {
        status,
        message: token.redact(&message),
    })
}

/// Deterministic post-turn board scorecard (numeric counts only; zero PII / geometry).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoardScorecard {
    pub erc_errors: u32,
    pub drc_errors: u32,
    pub open_nets: u32,
    pub routed_nets: u32,
    pub unplaced_components: u32,
}

/// Compute the deterministic post-turn board scorecard for `project`.
///
/// Designed to run off the UI thread on the detached `"turn-metrics"` thread
/// so finishing a turn never stalls frame rendering.
pub fn compute_board_scorecard(
    project: &Project,
    check_settings: &CheckSettings,
) -> BoardScorecard {
    let (erc_errors, drc_errors) = match sparksmith_core::issues::report(
        project,
        &sparksmith_core::library::Drafts::default(),
        &sparksmith_core::issues::IssueScope::All,
        check_settings,
    ) {
        Ok(rep) => {
            let erc = rep
                .rows
                .iter()
                .filter(|r| {
                    r.severity == sparksmith_core::issues::Severity::Error
                        && r.area == sparksmith_core::issues::IssueArea::Schematic
                })
                .count();
            let drc = rep
                .rows
                .iter()
                .filter(|r| {
                    r.severity == sparksmith_core::issues::Severity::Error
                        && r.area == sparksmith_core::issues::IssueArea::Board
                })
                .count();
            (
                u32::try_from(erc).unwrap_or(u32::MAX),
                u32::try_from(drc).unwrap_or(u32::MAX),
            )
        }
        Err(_) => (
            u32::try_from(sparksmith_core::erc::checks(project).len()).unwrap_or(u32::MAX),
            u32::try_from(sparksmith_core::layout::checks(project, check_settings).len())
                .unwrap_or(u32::MAX),
        ),
    };
    let airwires = sparksmith_core::layout::airwires(project);
    let open_set: BTreeSet<Id> = airwires.iter().map(|(a, _)| a.net).collect();

    let mut pad_counts: BTreeMap<Id, usize> = BTreeMap::new();
    for placed in placed_pads(project) {
        if let Some(net_id) = placed.net {
            *pad_counts.entry(net_id).or_default() += 1;
        }
    }
    let mut open_nets: u32 = 0;
    let mut routed_nets: u32 = 0;
    for net in &project.nets {
        if pad_counts.get(&net.id).copied().unwrap_or(0) < 2 {
            continue;
        }
        if open_set.contains(&net.id) {
            open_nets = open_nets.saturating_add(1);
        } else {
            routed_nets = routed_nets.saturating_add(1);
        }
    }
    let unplaced_components = u32::try_from(
        project
            .instances
            .iter()
            .filter(|inst| project.placement_of(inst.id).is_none())
            .count(),
    )
    .unwrap_or(u32::MAX);
    BoardScorecard {
        erc_errors,
        drc_errors,
        open_nets,
        routed_nets,
        unplaced_components,
    }
}

/// Lightweight per-turn client timing & diagnostic accumulator (zero PII or prompt text).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnMetricsCollector {
    run_id: Option<String>,
    turn: u32,
    autoroute_ms: Option<u64>,
    placement_ms: Option<u64>,
    drc_ms: Option<u64>,
    ui_frame_stall_ms: Option<u64>,
    describe_counts: BTreeMap<String, u32>,
    board_scorecard: Option<BoardScorecard>,
    subagent_count: Option<u32>,
    subagent_decision_chars: Option<u32>,
    sandbox_winner_applied: Option<bool>,
    user_steered: bool,
    user_undid: bool,
}

impl TurnMetricsCollector {
    pub fn new(run_id: Option<String>, turn: u32) -> Self {
        let run_id = run_id
            .map(|s| s.trim().to_owned())
            .filter(|s| is_valid_machine_code(s));
        Self {
            run_id,
            turn,
            ..Self::default()
        }
    }

    pub fn record_autoroute_ms(&mut self, ms: u64) {
        self.autoroute_ms = Some(self.autoroute_ms.unwrap_or(0).saturating_add(ms));
    }

    pub fn record_placement_ms(&mut self, ms: u64) {
        self.placement_ms = Some(self.placement_ms.unwrap_or(0).saturating_add(ms));
    }

    pub fn record_drc_ms(&mut self, ms: u64) {
        self.drc_ms = Some(self.drc_ms.unwrap_or(0).saturating_add(ms));
    }

    /// Classify wall-clock duration `ms` across autoroute, placement, and DRC
    /// buckets based on the catalog entry name(s) executed by a tool call.
    pub fn record_entries_timing(&mut self, entries: &[&str], ms: u64) {
        let mut has_autoroute = false;
        let mut has_placement = false;
        let mut has_drc = false;
        for &entry in entries {
            if entry == "layout.autoroute" {
                has_autoroute = true;
            } else if matches!(entry, "plan.place" | "block.arrange") {
                has_placement = true;
            } else if entry == "project.issues" || entry.starts_with("checks.") {
                has_drc = true;
            }
        }
        if has_autoroute {
            self.record_autoroute_ms(ms);
        }
        if has_placement {
            self.record_placement_ms(ms);
        }
        if has_drc {
            self.record_drc_ms(ms);
        }
    }

    /// Record the max UI frame delta observed during the active turn (in ms).
    pub fn record_ui_frame_stall_ms(&mut self, delta_ms: u64) {
        self.ui_frame_stall_ms = Some(
            self.ui_frame_stall_ms
                .map_or(delta_ms, |prev| prev.max(delta_ms)),
        );
    }

    /// Record a `describe` catalog lookup by verb name, dropping invalid or
    /// non-machine-code strings so hallucinated free text can never enter telemetry.
    pub fn record_describe(&mut self, verb_name: &str) {
        let clean = verb_name.trim();
        if !is_valid_machine_code(clean) {
            return;
        }
        if let Some(count) = self.describe_counts.get_mut(clean) {
            *count = count.saturating_add(1);
        } else if self.describe_counts.len() < MAX_REPRO_DIAGNOSTIC_CODES {
            self.describe_counts.insert(clean.to_owned(), 1);
        }
    }

    /// Record empirical metrics from a finished `spawn_agents` fan-out group.
    pub fn record_subagent_group_finished(&mut self, decisions: &[AgentDecision]) {
        if decisions.is_empty() {
            return;
        }
        let added = u32::try_from(decisions.len()).unwrap_or(u32::MAX);
        self.subagent_count = Some(self.subagent_count.unwrap_or(0).saturating_add(added));
        let chars = serde_json::to_string(decisions)
            .map(|s| u32::try_from(s.len()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        self.subagent_decision_chars = Some(
            self.subagent_decision_chars
                .unwrap_or(0)
                .saturating_add(chars),
        );
        if decisions
            .iter()
            .any(|d| d.isolation == Isolation::BoardClone)
            && self.sandbox_winner_applied.is_none()
        {
            self.sandbox_winner_applied = Some(false);
        }
    }

    /// Record that a `board_clone` subagent candidate changeset was applied.
    pub fn record_sandbox_winner_applied(&mut self) {
        self.sandbox_winner_applied = Some(true);
    }

    /// Record that the user injected a mid-run steering message during this turn.
    pub fn record_user_steered(&mut self) {
        self.user_steered = true;
    }

    /// Record whether the user undid the previous or current AI turn.
    pub fn record_user_undid(&mut self, undid: bool) {
        self.user_undid |= undid;
    }

    /// Attach a computed [`BoardScorecard`] to this turn.
    pub fn apply_board_scorecard(&mut self, scorecard: BoardScorecard) {
        self.board_scorecard = Some(scorecard);
    }

    /// Finalize this accumulator into a contract [`TurnMetrics`] payload.
    pub fn finish(self, stop_reason: Option<String>) -> TurnMetrics {
        let stop_reason = stop_reason
            .map(|s| s.trim().to_owned())
            .filter(|s| is_valid_machine_code(s));
        let (erc_errors, drc_errors, open_nets, routed_nets, unplaced_components) =
            match self.board_scorecard {
                Some(sc) => (
                    Some(sc.erc_errors),
                    Some(sc.drc_errors),
                    Some(sc.open_nets),
                    Some(sc.routed_nets),
                    Some(sc.unplaced_components),
                ),
                None => (None, None, None, None, None),
            };
        TurnMetrics {
            run_id: self.run_id,
            turn: self.turn,
            autoroute_ms: self.autoroute_ms,
            placement_ms: self.placement_ms,
            drc_ms: self.drc_ms,
            ui_frame_stall_ms: self.ui_frame_stall_ms,
            describe_counts: self.describe_counts,
            stop_reason,
            erc_errors,
            drc_errors,
            open_nets,
            routed_nets,
            unplaced_components,
            subagent_count: self.subagent_count,
            subagent_decision_chars: self.subagent_decision_chars,
            sandbox_winner_applied: self.sandbox_winner_applied,
            user_steered: Some(self.user_steered),
            user_undid: Some(self.user_undid),
        }
    }
}

/// Apply a [`BoardScorecard`] onto an already-built [`TurnMetrics`] struct.
pub fn attach_board_scorecard(metrics: &mut TurnMetrics, scorecard: BoardScorecard) {
    metrics.erc_errors = Some(scorecard.erc_errors);
    metrics.drc_errors = Some(scorecard.drc_errors);
    metrics.open_nets = Some(scorecard.open_nets);
    metrics.routed_nets = Some(scorecard.routed_nets);
    metrics.unplaced_components = Some(scorecard.unplaced_components);
}

fn is_valid_machine_code(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= sparksmith_hub_contract::limits::MAX_REPRO_DIAGNOSTIC_CODE_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::{WAIT, accept_within};
    use crate::model::AgentRole;
    use crate::subagent::SubagentStatus;
    use sparksmith_core::Engine;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..end]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    #[test]
    fn can_send_turn_metrics_enforces_provider_opt_in_and_nda_lock() {
        for mode in AiPrivacyMode::ALL {
            // BYOK / local providers are strictly rejected regardless of flags.
            assert!(!can_send_turn_metrics(
                Provider::Anthropic,
                true,
                false,
                mode
            ));
            assert!(!can_send_turn_metrics(
                Provider::OpenAiCompatible,
                true,
                false,
                mode
            ));
            // Opt-in OFF is strictly rejected.
            assert!(!can_send_turn_metrics(
                Provider::SparksmithAccount,
                false,
                false,
                mode
            ));
            // NDA / sovereign project lock is strictly rejected.
            assert!(!can_send_turn_metrics(
                Provider::SparksmithAccount,
                true,
                true,
                mode
            ));
            // SparksmithAccount + opt-in ON + not NDA-locked is allowed (including unlocked eu-sovereign).
            assert!(can_send_turn_metrics(
                Provider::SparksmithAccount,
                true,
                false,
                mode
            ));
        }
    }

    #[test]
    fn resolve_turn_metrics_url_handles_v1_suffix_and_rejects_remote_plain_http()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (_, u1) = resolve_turn_metrics_url("https://ai.sparksmith.io/v1")?;
        assert_eq!(u1, "https://ai.sparksmith.io/v1/telemetry/turn-metrics");
        let (_, u2) = resolve_turn_metrics_url("https://ai.sparksmith.io")?;
        assert_eq!(u2, "https://ai.sparksmith.io/v1/telemetry/turn-metrics");
        let (ep, u3) = resolve_turn_metrics_url("http://127.0.0.1:4321/v1/")?;
        assert!(ep.is_loopback());
        assert_eq!(u3, "http://127.0.0.1:4321/v1/telemetry/turn-metrics");
        let (_, u4) = resolve_turn_metrics_url("http://127.0.0.1:4321")?;
        assert_eq!(u4, "http://127.0.0.1:4321/v1/telemetry/turn-metrics");
        assert!(resolve_turn_metrics_url("http://ai.sparksmith.io/v1").is_err());
        Ok(())
    }

    #[test]
    fn post_turn_metrics_sends_exact_route_headers_and_json_to_loopback_server()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = std::thread::spawn(move || -> std::io::Result<String> {
            let Some(mut stream) = accept_within(&listener, WAIT) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "no client connected",
                ));
            };
            let req = read_http_request(&mut stream)?;
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes())?;
            Ok(req)
        });

        let mut collector = TurnMetricsCollector::new(Some("run-1234-abcd".into()), 2);
        collector.record_autoroute_ms(1420);
        collector.record_placement_ms(310);
        collector.record_drc_ms(85);
        collector.record_ui_frame_stall_ms(14);
        collector.record_describe("plan.propose");
        collector.record_describe("plan.propose");
        collector.record_describe("layout.autoroute");
        collector.record_user_steered();
        collector.apply_board_scorecard(BoardScorecard {
            erc_errors: 0,
            drc_errors: 1,
            open_nets: 2,
            routed_nets: 10,
            unplaced_components: 0,
        });
        let metrics = collector.finish(Some("converged".into()));

        let token = Secret::new("tok_test_secret_99").ok_or("secret")?;
        let ai_url = format!("http://{addr}/v1");
        let silence = Silence {
            after: Some(Duration::from_secs(5)),
            set_in: "test",
        };
        post_turn_metrics_with_project(
            &ai_url,
            &token,
            Some("acme/ctrl-board"),
            &metrics,
            silence,
        )?;

        let raw_req = handle.join().map_err(|_| "server thread panicked")??;
        let (head, body) = raw_req
            .split_once("\r\n\r\n")
            .ok_or("missing HTTP header terminator")?;
        let first_line = head.lines().next().unwrap_or_default();
        assert_eq!(first_line, "POST /v1/telemetry/turn-metrics HTTP/1.1");
        let lower_head = head.to_ascii_lowercase();
        assert!(lower_head.contains("authorization: bearer tok_test_secret_99"));
        assert!(lower_head.contains("content-type: application/json"));
        assert!(lower_head.contains("x-sparksmith-project: acme/ctrl-board"));

        let decoded: TurnMetrics = serde_json::from_str(body)?;
        assert_eq!(decoded, metrics);
        assert_eq!(decoded.erc_errors, Some(0));
        assert_eq!(decoded.drc_errors, Some(1));
        assert_eq!(decoded.open_nets, Some(2));
        assert_eq!(decoded.routed_nets, Some(10));
        assert_eq!(decoded.unplaced_components, Some(0));
        assert_eq!(decoded.user_steered, Some(true));
        assert_eq!(decoded.user_undid, Some(false));
        Ok(())
    }

    #[test]
    fn post_turn_metrics_rejects_invalid_strings_before_network_io()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let token = Secret::new("tok_test_secret").ok_or("secret")?;
        let silence = Silence {
            after: Some(Duration::from_secs(2)),
            set_in: "test",
        };
        let bad_stop = TurnMetrics {
            run_id: Some("run-valid".into()),
            turn: 1,
            stop_reason: Some("user prompt leaked here!".into()),
            ..TurnMetrics::default()
        };
        assert!(matches!(
            post_turn_metrics("http://127.0.0.1:1", &token, &bad_stop, silence),
            Err(Error::Config(_))
        ));

        let mut bad_desc = TurnMetrics {
            run_id: Some("run-valid".into()),
            turn: 1,
            ..TurnMetrics::default()
        };
        bad_desc
            .describe_counts
            .insert("free text with spaces".into(), 1);
        assert!(matches!(
            post_turn_metrics("http://127.0.0.1:1", &token, &bad_desc, silence),
            Err(Error::Config(_))
        ));
        Ok(())
    }

    #[test]
    fn turn_metrics_collector_accumulates_timings_describe_subagents_and_scorecard()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut c =
            TurnMetricsCollector::new(Some("550e8400-e29b-41d4-a716-446655440000".into()), 3);
        c.record_entries_timing(&["layout.autoroute"], 900);
        c.record_entries_timing(&["layout.autoroute"], 120);
        c.record_entries_timing(&["plan.place"], 250);
        c.record_entries_timing(&["block.arrange"], 75);
        c.record_entries_timing(&["project.issues"], 40);
        c.record_entries_timing(&["checks.copper"], 15);
        c.record_ui_frame_stall_ms(6);
        c.record_ui_frame_stall_ms(22);
        c.record_ui_frame_stall_ms(9);
        c.record_describe("plan.propose");
        c.record_describe("plan.propose");
        c.record_describe("layout.autoroute");
        // Free text must be silently dropped so TurnMetrics::check() never fails.
        c.record_describe("not a valid verb name!");
        c.record_describe("");

        let decisions = vec![
            AgentDecision {
                id: "t1".into(),
                role: AgentRole::LayoutSandbox,
                isolation: Isolation::BoardClone,
                status: SubagentStatus::Completed,
                summary: "Routed cleanly".into(),
                findings: vec!["0 open nets".into()],
                recommendations: vec![],
                scorecard: None,
                changeset_id: Some("cs-1".into()),
                turns_used: 2,
                usage: crate::usage::Usage::default(),
                requests_used: 2,
                usage_estimated: false,
            },
            AgentDecision {
                id: "t2".into(),
                role: AgentRole::Review,
                isolation: Isolation::ReadOnly,
                status: SubagentStatus::Completed,
                summary: "ERC clean".into(),
                findings: vec![],
                recommendations: vec![],
                scorecard: None,
                changeset_id: None,
                turns_used: 1,
                usage: crate::usage::Usage::default(),
                requests_used: 1,
                usage_estimated: false,
            },
        ];
        c.record_subagent_group_finished(&decisions);
        assert_eq!(c.sandbox_winner_applied, Some(false));
        c.record_sandbox_winner_applied();
        c.record_user_steered();
        c.record_user_undid(true);

        let engine = Engine::demo()?;
        let sc = compute_board_scorecard(engine.project(), engine.check_settings());
        c.apply_board_scorecard(sc);

        let metrics = c.finish(Some("converged".into()));
        metrics.check()?;
        assert_eq!(
            metrics.run_id.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(metrics.turn, 3);
        assert_eq!(metrics.autoroute_ms, Some(1020));
        assert_eq!(metrics.placement_ms, Some(325));
        assert_eq!(metrics.drc_ms, Some(55));
        assert_eq!(metrics.ui_frame_stall_ms, Some(22));
        assert_eq!(metrics.describe_counts.get("plan.propose"), Some(&2));
        assert_eq!(metrics.describe_counts.get("layout.autoroute"), Some(&1));
        assert_eq!(metrics.describe_counts.len(), 2);
        assert_eq!(metrics.stop_reason.as_deref(), Some("converged"));
        assert_eq!(metrics.subagent_count, Some(2));
        assert!(metrics.subagent_decision_chars.is_some_and(|n| n > 0));
        assert_eq!(metrics.sandbox_winner_applied, Some(true));
        assert_eq!(metrics.user_steered, Some(true));
        assert_eq!(metrics.user_undid, Some(true));
        assert_eq!(metrics.erc_errors, Some(sc.erc_errors));
        assert_eq!(metrics.drc_errors, Some(sc.drc_errors));
        assert_eq!(metrics.open_nets, Some(sc.open_nets));
        assert_eq!(metrics.routed_nets, Some(sc.routed_nets));
        assert_eq!(metrics.unplaced_components, Some(sc.unplaced_components));
        Ok(())
    }
}
